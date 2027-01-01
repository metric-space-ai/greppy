from __future__ import annotations

import hashlib
import json
import os
import pathlib
import re
import tempfile
import unittest

import tools.release_artifacts as release


REPOSITORY_ROOT = pathlib.Path(__file__).resolve().parents[1]


class ReleaseArtifactTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = pathlib.Path(self.temporary.name)

    @staticmethod
    def digest(data: bytes) -> str:
        return hashlib.sha256(data).hexdigest()

    def make_training_tree(self) -> tuple[pathlib.Path, pathlib.Path]:
        training = self.root / "training/qwen35"
        training.mkdir(parents=True)
        files = {
            "README.md": b"training evidence\n",
            "audit-report-2026-07-13.json.gz": b"published audit\n",
        }
        for name, data in files.items():
            (training / name).write_bytes(data)
        manifest = training / "MANIFEST.sha256"
        manifest.write_text(
            "".join(
                f"{self.digest(data)}  {name}\n" for name, data in sorted(files.items())
            ),
            encoding="ascii",
        )
        return training, manifest

    def test_windows_agent_control_scope_is_explicit_and_buildable(self) -> None:
        cli_root = REPOSITORY_ROOT / "crates/cli/src"
        lib = (cli_root / "lib.rs").read_text(encoding="utf-8")
        stub = (cli_root / "agent_control_stub.rs").read_text(encoding="utf-8")
        agent = (cli_root / "agent.rs").read_text(encoding="utf-8")
        sessions = (cli_root / "agent_sessions.rs").read_text(encoding="utf-8")

        self.assertIn(
            '#[cfg(not(unix))]\n#[path = "agent_control_stub.rs"]\npub mod agent_control;',
            lib,
        )
        self.assertIn("io::ErrorKind::Unsupported", stub)
        self.assertIn(
            "live agent control is not available on Windows in 0.4.0", stub
        )
        self.assertIn(
            "greppy agent serve is not available on Windows in 0.4.0", agent
        )
        self.assertIn("#[cfg(not(unix))]\n    {\n        let _ = session;", sessions)

    def test_winfsp_fork_builder_pins_and_imports_complete_wdk_dependency_set(
        self,
    ) -> None:
        builder = (REPOSITORY_ROOT / "tools/build_winfsp_fork.ps1").read_text(
            encoding="utf-8"
        )
        expected_packages = {
            "Microsoft.Windows.WDK.x64": (
                "c393d03dfb640b5c92f546b32f6770ef68cd3aaf691956e7d66d8e2c28a1b55e"
            ),
            "Microsoft.Windows.SDK.CPP.x64": (
                "c29ce7a4641cb37ee32ebb8078cc65cfbabc7025076bcfba869039204b1e960d"
            ),
            "Microsoft.Windows.SDK.CPP": (
                "5d31b38205bdd9ac761b4cb39fbbc6b7209b01c11194324afc674d7d119483a0"
            ),
        }
        for package, checksum in expected_packages.items():
            self.assertIn(package, builder)
            self.assertIn(checksum, builder)
        self.assertIn("Directory.Build.props", builder)
        self.assertIn("$propsImports", builder)
        self.assertIn("nuget verify -Signatures", builder)
        self.assertIn("apply --ignore-space-change --check", builder)
        self.assertIn("build\\Release\\greppyworkspacefsp-x64.sys", builder)
        self.assertIn("build\\Release\\greppyworkspacefsp-x64.dll", builder)
        self.assertIn("build\\Release\\greppyworkspacefsp-x64.lib", builder)
        self.assertIn("testing\\build\\Release\\winfsp-tests-x64.exe", builder)
        self.assertNotIn("/p:WindowsSdkDir=", builder)

    def test_signed_fskit_builder_requires_exact_profile_before_writing_app(
        self,
    ) -> None:
        builder = (
            REPOSITORY_ROOT / "platform/macos/build-fskit-app.sh"
        ).read_text(encoding="utf-8")
        profile_gate = builder.index(
            'signed FSKit builds require FSKIT_PROVISIONING_PROFILE'
        )
        app_profile_gate = builder.index(
            'signed FSKit builds require APP_PROVISIONING_PROFILE'
        )
        app_creation = builder.index(
            'mkdir -p "$app/Contents/MacOS" "$extension/Contents/MacOS"'
        )
        self.assertLess(profile_gate, app_creation)
        self.assertLess(app_profile_gate, app_creation)
        self.assertIn(
            '/usr/bin/security find-certificate -c "$identity" -p', builder
        )
        self.assertIn('/usr/bin/security cms -D -i "$fskit_profile"', builder)
        self.assertIn('/usr/bin/security cms -D -i "$app_profile"', builder)
        self.assertIn("tools/validate_macos_fskit_profile.py", builder)
        self.assertIn("--role fskit-extension", builder)
        self.assertIn("--role app", builder)
        self.assertIn("--signing-certificate-der", builder)
        self.assertIn(
            'cp "$app_profile" "$app/Contents/embedded.provisionprofile"',
            builder,
        )
        self.assertIn(
            'cp "$fskit_profile" "$extension/Contents/embedded.provisionprofile"',
            builder,
        )
        self.assertIn("com.apple.application-identifier", builder)
        self.assertIn("com.apple.developer.team-identifier", builder)
        self.assertIn('test "$signed_team_id" = "$profile_team_id"', builder)
        self.assertIn("-framework FSKit", builder)
        host = (
            REPOSITORY_ROOT
            / "platform/macos/GreppyWorkspaceApp/GreppyWorkspaceApp.swift"
        ).read_text(encoding="utf-8")
        self.assertIn("openFileSystemExtensionsSettings", host)
        filesystem = (
            REPOSITORY_ROOT
            / "platform/macos/GreppyWorkspaceFS/GreppyFileSystem.swift"
        ).read_text(encoding="utf-8")
        self.assertIn(
            'dataRoot: dataRoot.appendingPathComponent("core", isDirectory: true)',
            filesystem,
        )

    def test_training_archive_is_deterministic_and_self_verifying(self) -> None:
        _, manifest = self.make_training_tree()
        first = self.root / "first.tar.gz"
        second = self.root / "second.tar.gz"

        release.create_training_archive(self.root, manifest, first)
        release.create_training_archive(self.root, manifest, second)

        self.assertEqual(first.read_bytes(), second.read_bytes())
        release.verify_training_archive(first)

    def make_spdx_fixture(self) -> tuple[pathlib.Path, pathlib.Path, pathlib.Path]:
        dist = self.root / "dist"
        dist.mkdir()
        (dist / "greppy").write_bytes(b"binary")
        (dist / "README.md").write_text("read me\n", encoding="utf-8")
        cargo_lock = self.root / "Cargo.lock"
        cargo_lock.write_text(
            "version = 4\n\n"
            "[[package]]\n"
            'name = "dep"\n'
            'version = "1.2.3"\n'
            'source = "registry+https://github.com/rust-lang/crates.io-index"\n'
            f'checksum = "{"1" * 64}"\n\n'
            "[[package]]\n"
            'name = "greppy"\n'
            'version = "0.2.0"\n',
            encoding="utf-8",
        )
        sbom = self.root / "greppy.spdx.json"
        sbom.write_text(
            json.dumps(
                {
                    "spdxVersion": "SPDX-2.3",
                    "dataLicense": "CC0-1.0",
                    "SPDXID": "SPDXRef-DOCUMENT",
                    "name": "syft-generated",
                    "documentNamespace": "https://example.invalid/spdx/test",
                    "creationInfo": {
                        "created": "2026-07-13T00:00:00Z",
                        "creators": ["Tool: syft-test"],
                    },
                    "packages": [],
                    "relationships": [],
                }
            ),
            encoding="utf-8",
        )
        return dist, cargo_lock, sbom

    def test_spdx_binds_package_files_and_complete_lock_graph(self) -> None:
        dist, cargo_lock, sbom = self.make_spdx_fixture()

        release.augment_spdx(sbom, dist, cargo_lock, "x86_64-unknown-linux-gnu")
        release.verify_spdx(sbom, dist, cargo_lock, "x86_64-unknown-linux-gnu")

        document = json.loads(sbom.read_text(encoding="utf-8"))
        lock_packages = [
            package
            for package in document["packages"]
            if package["SPDXID"].startswith("SPDXRef-CargoLock-")
        ]
        self.assertEqual(
            {package["name"] for package in lock_packages}, {"dep", "greppy"}
        )
        root = next(
            package
            for package in document["packages"]
            if package["SPDXID"] == release.RELEASE_PACKAGE_ID
        )
        self.assertIn("do not assert inclusion", root["comment"])

    def test_spdx_rejects_package_content_changed_after_generation(self) -> None:
        dist, cargo_lock, sbom = self.make_spdx_fixture()
        release.augment_spdx(sbom, dist, cargo_lock, "x86_64-unknown-linux-gnu")
        (dist / "greppy").write_bytes(b"tampered")

        with self.assertRaises(release.ReleaseArtifactError):
            release.verify_spdx(sbom, dist, cargo_lock, "x86_64-unknown-linux-gnu")

    def test_spdx_inventory_mismatch_names_the_exact_dist_path(self) -> None:
        dist, cargo_lock, sbom = self.make_spdx_fixture()
        release.augment_spdx(sbom, dist, cargo_lock, "x86_64-unknown-linux-gnu")
        (dist / "unexpected.cache").write_bytes(b"runtime residue")

        with self.assertRaisesRegex(
            release.ReleaseArtifactError,
            r"dist files missing from SBOM=\['unexpected\.cache'\]",
        ):
            release.verify_spdx(sbom, dist, cargo_lock, "x86_64-unknown-linux-gnu")

    @unittest.skipIf(os.name == "nt", "symlink creation is not portable on Windows CI")
    def test_spdx_binds_symlink_identity_without_following_target(self) -> None:
        dist, cargo_lock, sbom = self.make_spdx_fixture()
        link = dist / "greppy-link"
        link.symlink_to("greppy")

        release.augment_spdx(sbom, dist, cargo_lock, "x86_64-unknown-linux-gnu")
        release.verify_spdx(sbom, dist, cargo_lock, "x86_64-unknown-linux-gnu")

        document = json.loads(sbom.read_text(encoding="utf-8"))
        entry = next(
            item
            for item in document["files"]
            if item["fileName"] == "./greppy-link"
        )
        self.assertEqual(entry["fileTypes"], ["OTHER"])
        self.assertEqual(entry["comment"], "Symbolic link target: greppy")

        link.unlink()
        link.symlink_to("README.md")
        with self.assertRaises(release.ReleaseArtifactError):
            release.verify_spdx(sbom, dist, cargo_lock, "x86_64-unknown-linux-gnu")

    def make_small_contract(self) -> pathlib.Path:
        contract = self.root / "contract.json"
        contract.write_text(
            json.dumps(
                {
                    "schema_version": release.CONTRACT_SCHEMA,
                    "repository": "metric-space-ai/greppy",
                    "assets": [
                        {"name": "payload.bin", "role": "package"},
                        {"name": "payload.bin.sha256", "role": "checksum-sidecar"},
                        {
                            "name": release.RELEASE_MANIFEST_NAME,
                            "role": "release-manifest",
                            "generated": True,
                        },
                        {
                            "name": release.AGGREGATE_CHECKSUM_NAME,
                            "role": "aggregate-checksums",
                            "generated": True,
                        },
                    ],
                }
            ),
            encoding="utf-8",
        )
        return contract

    def test_staging_enforces_exact_asset_names_and_checksums(self) -> None:
        source = self.root / "source"
        source.mkdir()
        payload = source / "payload.bin"
        payload.write_bytes(b"payload")
        (source / "payload.bin.sha256").write_text(
            f"{release._sha256_file(payload)}  payload.bin\n", encoding="ascii"
        )
        output = self.root / "publish"
        contract = self.make_small_contract()

        release.stage_release(source, output, contract, "a" * 40, "v0.2.0")
        release.verify_staged_release(output, contract, "a" * 40, "v0.2.0")
        self.assertEqual(
            {path.name for path in output.iterdir()},
            {
                "payload.bin",
                "payload.bin.sha256",
                release.RELEASE_MANIFEST_NAME,
                release.AGGREGATE_CHECKSUM_NAME,
            },
        )

        (output / "unexpected.txt").write_text("unexpected", encoding="utf-8")
        with self.assertRaises(release.ReleaseArtifactError):
            release.verify_staged_release(output, contract, "a" * 40, "v0.2.0")

    def test_optional_release_group_is_all_or_nothing(self) -> None:
        contract_path = self.root / "contract.json"
        contract_path.write_text(
            json.dumps(
                {
                    "schema_version": release.CONTRACT_SCHEMA,
                    "repository": "metric-space-ai/greppy",
                    "assets": [
                        {"name": "payload.bin", "role": "package"},
                        {"name": "payload.bin.sha256", "role": "checksum-sidecar"},
                        {
                            "name": "extra.bin",
                            "role": "package",
                            "optional_group": "extra",
                        },
                        {
                            "name": "extra.bin.sha256",
                            "role": "checksum-sidecar",
                            "optional_group": "extra",
                        },
                        {
                            "name": release.RELEASE_MANIFEST_NAME,
                            "role": "release-manifest",
                            "generated": True,
                        },
                        {
                            "name": release.AGGREGATE_CHECKSUM_NAME,
                            "role": "aggregate-checksums",
                            "generated": True,
                        },
                    ],
                }
            ),
            encoding="utf-8",
        )
        source = self.root / "source"
        source.mkdir()
        payload = source / "payload.bin"
        payload.write_bytes(b"payload")
        (source / "payload.bin.sha256").write_text(
            f"{release._sha256_file(payload)}  payload.bin\n", encoding="ascii"
        )
        output = self.root / "publish"
        release.stage_release(source, output, contract_path, "a" * 40, "v0.4.0")
        names = {path.name for path in output.iterdir()}
        self.assertNotIn("extra.bin", names)
        self.assertIn("payload.bin", names)
        release.verify_staged_release(output, contract_path, "a" * 40, "v0.4.0")

        extra = source / "extra.bin"
        extra.write_bytes(b"extra")
        partial = self.root / "partial"
        with self.assertRaises(release.ReleaseArtifactError) as caught:
            release.stage_release(source, partial, contract_path, "a" * 40, "v0.4.0")
        self.assertIn("optional release group extra is partial", str(caught.exception))

        (source / "extra.bin.sha256").write_text(
            f"{release._sha256_file(extra)}  extra.bin\n", encoding="ascii"
        )
        complete = self.root / "complete"
        release.stage_release(source, complete, contract_path, "a" * 40, "v0.4.0")
        self.assertIn("extra.bin", {path.name for path in complete.iterdir()})
        release.verify_staged_release(complete, contract_path, "a" * 40, "v0.4.0")
        (complete / "extra.bin").unlink()
        with self.assertRaises(release.ReleaseArtifactError) as caught:
            release.verify_staged_release(
                complete, contract_path, "a" * 40, "v0.4.0"
            )
        self.assertIn("optional release group extra is partial", str(caught.exception))

    def test_build_environment_record_is_bound_to_platform_commit_and_lock(
        self,
    ) -> None:
        cargo_lock = self.root / "Cargo.lock"
        cargo_lock.write_text("version = 4\n", encoding="utf-8")
        expected = release.BUILD_ENVIRONMENTS["build-environment-linux-x86_64.json"]
        record = self.root / "build-environment-linux-x86_64.json"
        record.write_text(
            json.dumps(
                {
                    "schema_version": release.BUILD_ENVIRONMENT_SCHEMA,
                    "git_commit": "b" * 40,
                    **expected,
                    "machine_arch": "x86_64",
                    "rustc": {
                        "host": expected["rust_host"],
                        "release": "1.95.0",
                        "commit-hash": "c" * 40,
                    },
                    "cargo": "cargo 1.95.0 (test)",
                    "cargo_lock_sha256": release._sha256_file(cargo_lock),
                    "github_run_id": "1234",
                    "github_run_attempt": "1",
                }
            ),
            encoding="utf-8",
        )

        release.verify_build_environment_record(record, expected, "b" * 40, cargo_lock)
        contents = json.loads(record.read_text(encoding="utf-8"))
        contents["rust_host"] = "wrong-target"
        record.write_text(json.dumps(contents), encoding="utf-8")
        with self.assertRaises(release.ReleaseArtifactError):
            release.verify_build_environment_record(
                record, expected, "b" * 40, cargo_lock
            )

    def test_repository_contract_lists_every_asset_exactly_once(self) -> None:
        contract = release.load_contract(
            REPOSITORY_ROOT / "tools/release_asset_contract.v1.json"
        )
        names = [asset["name"] for asset in contract["assets"]]

        self.assertEqual(len(names), 38)
        self.assertEqual(len(names), len(set(names)))
        self.assertIn(release.TRAINING_ARCHIVE_NAME, names)
        self.assertIn("build-environment-windows-x86_64.json", names)
        self.assertIn("greppy-windows-x86_64.msi", names)
        self.assertIn("greppy-windows-driver-contract.json", names)
        self.assertIn("greppy-windows-driver-signature-evidence.json", names)
        self.assertIn("greppyworkspacefsp-x64.cat", names)
        self.assertIn("runtime-footprint-macos-arm64-metal.json", names)
        self.assertNotIn("runtime-footprint-macos-arm64-cpu.json", names)
        self.assertNotIn("greppy-windows-x86_64.zip", names)
        # Release scope (SECURITY.md): the Windows runtime footprint is measured
        # out of band (hours-long CPU index on the hosted runner), and the
        # edit-regime coding benchmark publishes per commit but does not gate.
        self.assertNotIn("runtime-footprint-windows-x86_64-cpu.json", names)
        # The CPU package is an installable asset. Its multi-hour footprint is
        # not a release gate; CUDA inference acceptance stays on the CUDA lane.
        self.assertNotIn("runtime-footprint-linux-x86_64-cpu.json", names)
        self.assertIn("greppy-linux-x86_64-cpu.deb", names)
        # One file for every distribution. The installer looks for "linux-x86_64"
        # and must not take it instead of the package with GPU support.
        self.assertIn("greppy-linux-static-x86_64.tar.gz", names)
        self.assertNotIn("linux-x86_64", "greppy-linux-static-x86_64.tar.gz")
        self.assertNotIn("greppy-agent-benchmark.tar.gz", names)
        self.assertNotIn("greppy-agent-benchmark.tar.gz.sha256", names)
        self.assertNotIn("greppy-coding-benchmark.tar.gz", names)
        windows = [
            asset
            for asset in contract["assets"]
            if asset.get("optional_group") == "windows-x86_64"
        ]
        self.assertEqual(
            {asset["name"] for asset in windows},
            {
                "greppy-windows-x86_64.msi",
                "greppy-windows-x86_64.msi.sha256",
                "greppy-windows-x86_64.msi.spdx.json",
                "build-environment-windows-x86_64.json",
                "greppy-windows-driver-contract.json",
                "greppy-windows-driver-signature-evidence.json",
                "greppyworkspacefsp-x64.cat",
                "greppy-winfsp-source.tar.gz",
                "greppy-winfsp-source.tar.gz.sha256",
            },
        )
        summary_quality = [
            asset
            for asset in contract["assets"]
            if asset.get("optional_group") == "summary-quality"
        ]
        self.assertEqual(
            {asset["name"] for asset in summary_quality},
            {"greppy-summary-quality.tar.gz", "greppy-summary-quality.tar.gz.sha256"},
        )
        self.assertFalse(
            any(
                asset.get("optional_group")
                for asset in contract["assets"]
                if asset not in windows and asset not in summary_quality
            )
        )

    def test_release_publish_excludes_cpu_only_windows_and_unrun_cow_performance(
        self,
    ) -> None:
        workflow = (REPOSITORY_ROOT / ".github/workflows/release.yml").read_text(
            encoding="utf-8"
        )
        self.assertIn(
            "fromJSON(needs.windows-signing-secrets.outputs.build_include)",
            workflow,
        )
        self.assertIn(
            "fromJSON(needs.windows-signing-secrets.outputs.verify_include)",
            workflow,
        )
        self.assertNotIn("do-not-exclude", workflow)
        import tools.emit_release_matrix as matrix_emit

        self.assertFalse(matrix_emit.signing_enabled({}))
        self.assertTrue(
            matrix_emit.signing_enabled({name: "set" for name in matrix_emit.SECRET_ENV})
        )
        without = matrix_emit.filtered_includes(False)
        with_signing = matrix_emit.filtered_includes(True)
        for key in ("build", "verify"):
            self.assertEqual(
                [row["name"] for row in with_signing[key]],
                [row["name"] for row in without[key]],
            )
            self.assertNotIn(
                "windows-x86_64", [row["name"] for row in with_signing[key]]
            )
        self.assertEqual(
            [row["features"] for row in with_signing["build"]],
            ["metal", "cuda", "cpu"],
        )
        output = self.root / "release-matrix-output"
        matrix_emit.write_github_output(
            output, {name: "set" for name in matrix_emit.SECRET_ENV}
        )
        emitted = dict(line.split("=", 1) for line in output.read_text().splitlines())
        self.assertEqual(emitted["enabled"], "true")
        self.assertEqual(
            [row["name"] for row in json.loads(emitted["build_include"])],
            ["macos-arm64", "linux-x86_64", "linux-x86_64-cpu"],
        )
        self.assertEqual(
            [row["name"] for row in json.loads(emitted["verify_include"])],
            ["macos-arm64", "linux-x86_64-no-toolkit", "linux-x86_64-cpu"],
        )
        invalid_matrix = json.loads(
            (REPOSITORY_ROOT / "tools/release_matrix.json").read_text(
                encoding="utf-8"
            )
        )
        linux = next(
            row for row in invalid_matrix["build"] if row["name"] == "linux-x86_64"
        )
        linux["features"] = "cpu-only"
        with self.assertRaisesRegex(
            ValueError,
            "invalid production release backend for linux-x86_64: "
            "expected features='cuda', got 'cpu-only'",
        ):
            matrix_emit.filtered_includes(True, invalid_matrix)
        self.assertIn("cow_performance_ok", workflow)
        self.assertIn("cow_performance_failed", workflow)
        self.assertIn("Exact-SHA three-platform performance set", workflow)
        self.assertIn(
            "Exact-SHA three-platform performance set failed for $GITHUB_SHA",
            workflow,
        )
        self.assertIn("Not a publish blocker.", workflow)
        self.assertNotIn(
            "no successful exact-SHA three-platform performance set exists",
            workflow,
        )

    def test_release_workflow_keeps_hardening_gates(self) -> None:
        workflow = (REPOSITORY_ROOT / ".github/workflows/release.yml").read_text(
            encoding="utf-8"
        )
        ci_workflow = (REPOSITORY_ROOT / ".github/workflows/ci.yml").read_text(
            encoding="utf-8"
        )

        self.assertIn("cargo build --locked --release", workflow)
        self.assertNotIn("native agent fallback", ci_workflow)
        self.assertIn("portable agent fail-closed", ci_workflow)
        self.assertIn("tools.test_portable_cow_performance", workflow)
        matrix = json.loads(
            (REPOSITORY_ROOT / "tools/release_matrix.json").read_text(encoding="utf-8")
        )
        windows_build = next(
            row for row in matrix["build"] if row["name"] == "windows-x86_64"
        )
        macos_build = next(row for row in matrix["build"] if row["name"] == "macos-arm64")
        self.assertEqual(macos_build["footprint_devices"], "metal")
        self.assertEqual(windows_build["features"], "cpu-only")
        self.assertNotEqual(windows_build["features"], "cpu")
        self.assertIn("--features ${{ matrix.features }}", workflow)
        self.assertIn("record-build-environment", workflow)
        self.assertEqual(
            release.BUILD_ENVIRONMENTS[
                "build-environment-windows-x86_64.json"
            ]["build_features"],
            "cpu-only",
        )
        self.assertIn("create-training-archive", workflow)
        self.assertIn("augment-spdx", workflow)
        self.assertIn("stage-release", workflow)
        self.assertIn("[IO.File]::WriteAllText(", workflow)
        self.assertIn("$bytes -contains [byte]13", workflow)
        self.assertNotIn("| Set-Content -Encoding ascii", workflow)
        self.assertIn('gh release create "$GITHUB_REF_NAME"', workflow)
        self.assertIn('--commit "$GITHUB_SHA"', workflow)
        self.assertIn('test "$sq_sha" = "$GITHUB_SHA"', workflow)
        self.assertNotIn("softprops/action-gh-release", workflow)
        self.assertNotIn("wc -l < release-assets/SHA256SUMS", workflow)

        self.assertNotIn("--workflow agent-benchmark.yml", workflow)
        self.assertIn("ci.yml codeql.yml security-audit.yml filesystem-cow.yml; do", workflow)
        self.assertIn("Exact-SHA three-platform performance set", workflow)
        self.assertIn("cow_performance_ok", workflow)
        self.assertNotIn("greppy-agent-benchmark", workflow)
        self.assertEqual(
            next(row["asset"] for row in matrix["build"] if row["name"] == "macos-arm64"),
            "greppy-macos-arm64.pkg",
        )
        self.assertIn("platform/macos/build-fskit-pkg.sh", workflow)
        application_import = workflow.index("Import macOS application identity")
        application_notarize = workflow.index(
            "Notarize and staple macOS FSKit application"
        )
        dry_run_upload = workflow.index(
            "Upload notarized macOS FSKit application for signed dry-run activation"
        )
        installer_import = workflow.index("Import macOS installer identity")
        package_macos = workflow.index("Package (macOS)")
        self.assertLess(application_import, application_notarize)
        self.assertLess(application_notarize, dry_run_upload)
        self.assertLess(dry_run_upload, installer_import)
        self.assertLess(installer_import, package_macos)
        self.assertIn("MACOS_FSKIT_APP_PROVISIONING_PROFILE_BASE64", workflow)
        self.assertIn(
            "MACOS_FSKIT_EXTENSION_PROVISIONING_PROFILE_BASE64", workflow
        )
        self.assertIn('test -n "$APP_PROFILE_BASE64"', workflow)
        self.assertIn('test -n "$FSKIT_PROFILE_BASE64"', workflow)
        self.assertIn('APP_PROVISIONING_PROFILE="$app_profile"', workflow)
        self.assertIn(
            'FSKIT_PROVISIONING_PROFILE="$fskit_profile"', workflow
        )
        self.assertIn('xcrun stapler staple "${{ matrix.asset }}"', workflow)
        self.assertIn('spctl --assess --type install', workflow)
        self.assertIn(
            'test -f "$app_profile" && test ! -L "$app_profile"', workflow
        )
        self.assertIn(
            'test -f "$extension_profile" && test ! -L "$extension_profile"',
            workflow,
        )
        self.assertIn(
            '--extract-certificates="$profile_evidence/codesign" "$app"',
            workflow,
        )
        self.assertIn(
            'if [[ "$GITHUB_REF" == refs/tags/* || "${{ inputs.sign_dry_run }}" == true ]]; then',
            workflow,
        )
        self.assertEqual(
            workflow.count("python3 tools/validate_macos_fskit_profile.py"),
            2,
        )
        clean_macos = workflow.index("Verify clean macOS installer")
        app_profile_validation = workflow.index(
            "--bundle-id ai.metricspace.greppy.workspacefs", clean_macos
        )
        extension_profile_validation = workflow.index(
            "--bundle-id ai.metricspace.greppy.workspacefs.extension",
            clean_macos,
        )
        self.assertLess(clean_macos, app_profile_validation)
        self.assertLess(app_profile_validation, extension_profile_validation)
        self.assertNotIn("greppy-macos-arm64.tar.gz", workflow)
        self.assertIn("greppy-linux-x86_64.deb", workflow)
        self.assertIn("greppy-linux-x86_64.rpm", workflow)
        self.assertIn("platform/linux/build-packages.sh", workflow)
        self.assertIn("crates/web-runtime/scripts/package-web-runtime.sh", workflow)
        self.assertIn("target/web-runtime-dist", workflow)
        self.assertIn("crates/web-runtime/target/release/web-runtime", workflow)
        self.assertEqual(
            workflow.count(
                "--entitlements crates/web-runtime/scripts/entitlements.plist"
            ),
            2,
        )
        web_runtime_entitlements = (
            REPOSITORY_ROOT / "crates/web-runtime/scripts/entitlements.plist"
        ).read_text(encoding="utf-8")
        self.assertIn(
            "com.apple.security.cs.allow-jit", web_runtime_entitlements
        )
        self.assertIn(
            "com.apple.security.cs.allow-unsigned-executable-memory",
            web_runtime_entitlements,
        )
        self.assertIn(
            "- name: Build the linked web runtime\n        if: runner.os != 'Windows'",
            workflow,
        )
        self.assertIn(
            "- name: Verify linked runtime contains the release input contracts\n"
            "        if: runner.os != 'Windows'",
            workflow,
        )
        self.assertNotIn("Pin Windows LLVM archive tools", workflow)
        self.assertIn(
            '"BINDGEN_EXTRA_CLANG_ARGS=-resource-dir=$resource_dir"', workflow
        )
        self.assertNotIn(
            '"BINDGEN_EXTRA_CLANG_ARGS=--resource-dir=$resource_dir"', workflow
        )
        self.assertIn("fund-034-input-receipts", workflow)
        self.assertIn("fund-038-implicit-submit", workflow)
        self.assertIn("fund-033-checkbox-activation", workflow)
        # A marker that the source no longer holds stops the release.
        runtime = REPOSITORY_ROOT / "crates/web-runtime/runtime"
        source = "".join(
            path.read_text(encoding="utf-8")
            for folder in ("src", "js")
            for path in sorted((runtime / folder).rglob("*.[rj]s"))
        )
        markers = re.findall(r'"fund-[\w-]+": b"([^"]+)"', workflow)
        self.assertEqual(len(markers), 3)
        for marker in markers:
            self.assertIn(marker, source)
        self.assertIn("GREPPY_SOURCE_COMMIT: ${{ github.sha }}", workflow)
        self.assertIn("web-runtime-ci.yml", workflow)
        self.assertIn("--manifest-path crates/web-runtime/Cargo.toml", workflow)
        self.assertNotIn(
            "signtool sign /fd SHA256 /tr 'http://timestamp.digicert.com' /td SHA256 /f $cert /p $env:CERTIFICATE_PASSWORD crates/web-runtime/target/release/web-runtime.exe",
            workflow,
        )
        self.assertNotIn(
            "Copy-Item target/web-runtime-dist dist/web-runtime -Recurse",
            workflow,
        )
        self.assertIn('deb_root="$clean/deb"', workflow)
        self.assertIn('rpm_root="$clean/rpm"', workflow)
        self.assertIn('"$deb_bin/greppy" workspace doctor --json', workflow)
        self.assertNotIn("greppy-linux-x86_64.tar.gz", workflow)
        self.assertIn("greppy-workspace-provider.exe", workflow)
        self.assertNotIn("winfsp-2.1.25156.msi", workflow)
        self.assertIn("tools/build_winfsp_fork.ps1", workflow)
        self.assertIn("greppyworkspacefsp-x64.dll", workflow)
        self.assertIn("greppyworkspacefsp-x64.sys", workflow)
        self.assertIn("tools/build_windows_msi.ps1", workflow)
        self.assertIn("signtool verify /kp /all /v", workflow)
        self.assertIn("WINDOWS_SIGNED_WINFSP_DRIVER_BASE64", workflow)
        self.assertIn("WINDOWS_SIGNED_WINFSP_CATALOG_BASE64", workflow)
        self.assertIn("verify_windows_driver_signatures.ps1", workflow)
        self.assertIn("attestation-signed driver is not release eligible", (
            REPOSITORY_ROOT / "tools/verify_windows_driver_signatures.ps1"
        ).read_text(encoding="utf-8"))
        self.assertIn("tools/package_winfsp_source.py create", workflow)
        self.assertIn("greppy-winfsp-source.tar.gz", workflow)
        self.assertIn(
            "signtool sign /fd SHA256 /tr 'http://timestamp.digicert.com' /td SHA256 /f $cert /p $env:CERTIFICATE_PASSWORD target/release/greppy-workspace-provider.exe",
            workflow,
        )
        self.assertNotIn("Windows direct-download binary is unsigned by design", workflow)
        linux_packager = (
            REPOSITORY_ROOT / "platform/linux/build-packages.sh"
        ).read_text(encoding="utf-8")
        self.assertIn("WINFSP-*|RIFT-*", linux_packager)
        self.assertIn('STAGING_ROOT=$(realpath -m "$7")', linux_packager)
        self.assertIn('WEB_RUNTIME_DIST=$3', linux_packager)
        self.assertIn(
            'cp -a "$WEB_RUNTIME_DIST" "$STAGING_ROOT/usr/lib/greppy/bin/web-runtime"',
            linux_packager,
        )
        self.assertIn("%global __strip /bin/true", linux_packager)
        self.assertIn("%global _build_id_links none", linux_packager)
        self.assertIn("greppy-workspace-provider.service", linux_packager)
        self.assertIn("default.target.wants/greppy-workspace-provider.service", workflow)
        macos_app_builder = (
            REPOSITORY_ROOT / "platform/macos/build-fskit-app.sh"
        ).read_text(encoding="utf-8")
        self.assertIn("GREPPY_WEB_RUNTIME_DIST", macos_app_builder)
        self.assertIn(
            '"$app/Contents/Resources/bin/web-runtime/bin/web-runtime"',
            macos_app_builder,
        )
        # `--version` ends with the commit; the built-in Git needs iconv.
        self.assertIn("--version | awk '{print $2}'", macos_app_builder)
        self.assertIn("    -liconv \\\n", macos_app_builder)
        macos_pkg_builder = (
            REPOSITORY_ROOT / "platform/macos/build-fskit-pkg.sh"
        ).read_text(encoding="utf-8")
        self.assertIn(
            "Contents/Resources/bin/web-runtime/bin/web-runtime",
            macos_pkg_builder,
        )
        windows_msi_builder = (
            REPOSITORY_ROOT / "tools/build_windows_msi.ps1"
        ).read_text(encoding="utf-8")
        self.assertNotIn("web-runtime\\bin\\web-runtime.exe", windows_msi_builder)
        self.assertNotIn("web-runtime\\.greppy-web-runtime-dist", windows_msi_builder)
        web_runtime_packager = (
            REPOSITORY_ROOT / "crates/web-runtime/scripts/package-web-runtime.sh"
        ).read_text(encoding="utf-8")
        self.assertIn('"source_commit": source_commit', web_runtime_packager)
        self.assertIn('"source_tree_dirty": source_tree_dirty == "true"', web_runtime_packager)
        self.assertIn(
            "refusing a production-signed web runtime from a dirty source tree",
            web_runtime_packager,
        )
        web_runtime_ci = (
            REPOSITORY_ROOT / ".github/workflows/web-runtime-ci.yml"
        ).read_text(encoding="utf-8")
        self.assertIn("session daemon three-run stability", web_runtime_ci)
        self.assertIn("for attempt in 1 2 3", web_runtime_ci)
        # Release tags are cut on main: the suite runs on every push there and
        # on pull requests that touch the web runtime (#325 dropped the
        # duplicate run for every feature-branch push).
        self.assertIn("branches: ['main']", web_runtime_ci)
        self.assertIn("pull_request:", web_runtime_ci)
        self.assertIn("Build exact Greppy CLI test asset", web_runtime_ci)
        self.assertIn("CI: 'true'", web_runtime_ci)
        self.assertIn("--features ci-test-assets", web_runtime_ci)
        self.assertIn("PLAYWRIGHT_VERSION: '1.62.1'", web_runtime_ci)
        self.assertIn("playwright@$PLAYWRIGHT_VERSION", web_runtime_ci)
        self.assertIn("PLAYWRIGHT_PACKAGE=", web_runtime_ci)
        self.assertIn("PLAYWRIGHT_BROWSERS_PATH=", web_runtime_ci)
        self.assertNotIn("RIFT-MIT", workflow)
        cow_workflow = (
            REPOSITORY_ROOT / ".github/workflows/filesystem-cow.yml"
        ).read_text(encoding="utf-8")
        self.assertIn("MACOS_FSKIT_APP_PROVISIONING_PROFILE_BASE64", cow_workflow)
        self.assertIn(
            "MACOS_FSKIT_EXTENSION_PROVISIONING_PROFILE_BASE64", cow_workflow
        )
        self.assertIn(
            "CODE_SIGN_IDENTITY: ${{ secrets.MACOS_SIGNING_IDENTITY }}",
            cow_workflow,
        )
        self.assertNotIn("vars.MACOS_CODE_SIGN_IDENTITY", cow_workflow)
        self.assertIn('APP_PROVISIONING_PROFILE="$app_profile"', cow_workflow)
        self.assertIn(
            'FSKIT_PROVISIONING_PROFILE="$fskit_profile"', cow_workflow
        )
        portable_lifecycle = cow_workflow.split("portable-agent-contract:", 1)[1]
        self.assertIn("name: Portable agent lifecycle (${{ matrix.os }})", portable_lifecycle)
        self.assertIn("os: [ubuntu-latest, macos-15, windows-2022]", portable_lifecycle)
        self.assertNotIn("windows-latest", cow_workflow)
        self.assertIn("full_platform_performance:", cow_workflow)
        self.assertIn("runs-on: [self-hosted, macOS, ARM64", cow_workflow)
        self.assertIn("name: Windows x86_64 real WinFsp performance", cow_workflow)
        self.assertIn("name: Exact-SHA three-platform performance set", cow_workflow)
        self.assertIn("verify_portable_cow_performance.py", cow_workflow)
        self.assertNotIn("Build linked web runtime for MSI authoring", cow_workflow)
        windows_provider_job = cow_workflow.split("windows-winfsp:", 1)[1].split(
            "portable-agent-contract:", 1
        )[0]
        self.assertIn("timeout-minutes: 45", windows_provider_job)
        self.assertNotIn(
            "crates/web-runtime/scripts/package-web-runtime.sh", cow_workflow
        )
        self.assertNotIn("GREPPY_SOURCE_COMMIT: ${{ github.sha }}", cow_workflow)
        self.assertNotIn(
            "Copy-Item target\\release\\web-runtime-dist (Join-Path $dist 'web-runtime') -Recurse",
            cow_workflow,
        )
        readme = (REPOSITORY_ROOT / "README.md").read_text(encoding="utf-8")
        portable_docs = (
            REPOSITORY_ROOT / "docs/portable-cow-workspaces.md"
        ).read_text(encoding="utf-8")
        security = (REPOSITORY_ROOT / "SECURITY.md").read_text(encoding="utf-8")
        self.assertNotIn("agent benchmark, and the summary-quality gate", readme)
        self.assertNotIn("works in a disposable worktree", readme)
        self.assertIn("uses a private portable CoW workspace", readme)
        self.assertNotIn("version=v0.3.2", readme)
        self.assertNotIn("releases/tag/v0.3.2", readme)
        self.assertNotIn("navigation benchmark is a hard", security)
        self.assertIn("never gate publication", security)
        self.assertNotIn("version=v0.3.2", security)
        self.assertNotIn("$version = 'v0.3.2'", security)
        self.assertNotIn("`--workspace-backend auto`", security)
        self.assertNotIn("unless `--fresh` is selected", security)
        self.assertNotIn("falls back to a full private Store", security)
        self.assertIn("has no Rift, reflink, native snapshot, or Git-", security)
        self.assertIn("it never selects another\nworkspace backend", security)
        self.assertIn("Developer-ID provisioning profile", readme)
        self.assertIn(
            "ai.metricspace.greppy.workspacefs.extension", portable_docs
        )
        self.assertIn(
            "Notarization without these profiles is insufficient", portable_docs
        )
        # One Unix footprint invocation remains; the Windows measurement is out
        # of band (see the release-scope comment in release.yml). Manual
        # packaging dry-runs may skip the hours-long diagnostic, but immutable
        # release tags must always execute and verify it.
        self.assertGreaterEqual(workflow.count("--timeout-seconds 7200"), 1)
        self.assertIn('if [ "$device" = cpu ]', workflow)
        self.assertIn("measure_runtime_footprint:", workflow)
        self.assertIn(
            "runner.os != 'Windows' && matrix.footprint_devices != '' && (startsWith(github.ref, 'refs/tags/') || inputs.measure_runtime_footprint)",
            workflow,
        )
        self.assertEqual(
            workflow.count(
                'if [[ "$GITHUB_REF" == refs/tags/* || "${{ inputs.measure_runtime_footprint }}" == true ]]'
            ),
            1,
        )

        windows_smoke = (
            REPOSITORY_ROOT / "bench/release_package_smoke.ps1"
        ).read_text(encoding="utf-8")
        self.assertNotIn("web-runtime\\bin\\web-runtime.exe", windows_smoke)
        self.assertNotIn("web doctor --json", windows_smoke)
        self.assertIn(
            "web tool is not available on Windows in 0.4.0", windows_smoke
        )
        self.assertNotIn(' semantic-search \'', windows_smoke)
        self.assertIn(" search --json ", windows_smoke)
        windows_daemon_stress = (
            REPOSITORY_ROOT / "bench/release_daemon_stress.ps1"
        ).read_text(encoding="utf-8")
        self.assertIn("NamedPipeClientStream", windows_daemon_stress)
        self.assertIn("Stop-Process", windows_daemon_stress)
        self.assertIn("BurstEmbedding", windows_daemon_stress)
        self.assertIn("BurstSummary", windows_daemon_stress)
        self.assertIn("flood-evidence=", windows_daemon_stress)
        self.assertIn("flood-evidence.json", windows_daemon_stress)
        self.assertIn("raw_response", windows_daemon_stress)
        self.assertIn("rejected_delta", windows_daemon_stress)
        self.assertIn("Get-EmbeddingModelKey", windows_daemon_stress)
        self.assertIn("Get-SummaryModelContract", windows_daemon_stress)
        self.assertIn("$warmup.prompt_version", windows_daemon_stress)
        self.assertIn("JsonString(modelKey)", windows_daemon_stress)
        self.assertIn(',\\\"pv\\\":', windows_daemon_stress)
        self.assertIn(',\\\"mk\\\":', windows_daemon_stress)
        self.assertIn(',\\\"text\\\":', windows_daemon_stress)
        self.assertNotIn('"\\\"op\\\":\\\"infer\\\""', windows_daemon_stress)
        self.assertIn("inference_ok", windows_daemon_stress)
        self.assertIn("unexpected", windows_daemon_stress)
        self.assertIn("summary flood returned incomplete or invalid outcomes", windows_daemon_stress)
        self.assertIn(
            "busy 48-client flood returned incomplete or invalid outcomes",
            windows_daemon_stress,
        )
        self.assertIn(
            "26-client burst returned incomplete or invalid outcomes",
            windows_daemon_stress,
        )
        self.assertIn(
            "daemon counted capacity rejections but no client received a classified response",
            windows_daemon_stress,
        )
        self.assertIn("attempt < 3", windows_daemon_stress)
        self.assertIn("[int]$ChildTimeoutSeconds = 900", windows_daemon_stress)
        self.assertIn("function Wait-GreppyChild", windows_daemon_stress)
        self.assertEqual(windows_daemon_stress.count("Wait-GreppyChild $"), 3)
        self.assertNotIn(".Process.WaitForExit()", windows_daemon_stress)
        self.assertIn(
            "first graph command prewarm daemon readiness", windows_daemon_stress
        )
        self.assertIn(
            "'--root', $RepoEmbed, 'search-symbol', 'ScoreLimits', '--json'",
            windows_daemon_stress,
        )
        self.assertIn(
            "$script:PrewarmNavigation = Start-GreppyProcess",
            windows_daemon_stress,
        )
        self.assertIn(
            "first graph command process and redirected streams to close after async daemon prewarm",
            windows_daemon_stress,
        )
        self.assertIn("stdout_completed", windows_daemon_stress)
        self.assertIn("stderr_completed", windows_daemon_stress)
        self.assertIn("prewarm-navigation=", windows_daemon_stress)
        self.assertIn("prewarm-navigation.json", windows_daemon_stress)
        self.assertLess(
            windows_daemon_stress.index(
                "embedding daemon endpoint after first graph-command prewarm"
            ),
            windows_daemon_stress.index(
                "first graph command process and redirected streams to close after async daemon prewarm"
            ),
        )
        self.assertLess(
            windows_daemon_stress.index(
                "first graph command process and redirected streams to close after async daemon prewarm"
            ),
            windows_daemon_stress.index("prewarm-navigation.json"),
        )
        self.assertIn(
            "embedding daemon endpoint after first graph-command prewarm",
            windows_daemon_stress,
        )
        self.assertIn("background-jobs=", windows_daemon_stress)
        self.assertIn("index-outputs=", windows_daemon_stress)
        self.assertIn("index-status=", windows_daemon_stress)
        self.assertIn("function Write-FailureDiagnostics", windows_daemon_stress)
        self.assertIn("Get-CimInstance Win32_Process", windows_daemon_stress)
        self.assertIn("fail-closed daemon diagnostics", windows_daemon_stress)
        self.assertIn("GREPPY_EMBED_DAEMON_MODEL_TTL_S", windows_daemon_stress)
        self.assertIn(
            "Copy-Item bench/release_daemon_stress.ps1", workflow
        )
        self.assertIn(
            "(Join-Path $adminRoot 'release_daemon_stress.ps1')", workflow
        )
        self.assertNotIn("TODO(windows daemon stress)", workflow)

        unix_smoke = (
            REPOSITORY_ROOT / "bench/release_package_smoke.sh"
        ).read_text(encoding="utf-8")
        self.assertIn('WEB_RUNTIME_DIST="$BIN_DIR/web-runtime"', unix_smoke)
        self.assertIn('"$BIN" web doctor --json', unix_smoke)
        self.assertNotIn('" semantic-search', unix_smoke)
        self.assertGreaterEqual(unix_smoke.count(" search --json"), 4)
        self.assertNotIn("pgrep -f", unix_smoke)
        self.assertIn('find "$RUNTIME_BASE"', unix_smoke)

        for probe_path in (
            "bench/release_daemon_stress.sh",
            "bench/hardware_evidence.sh",
        ):
            probe = (REPOSITORY_ROOT / probe_path).read_text(encoding="utf-8")
            self.assertNotRegex(probe, r'\$BIN[^\n]*\bsemantic-search\b')
            self.assertIn(" search --json ", probe)

        self.assertIn('"$BIN" web status --json', unix_smoke)
        self.assertIn(".result.process_health.healthy == true", unix_smoke)

    def test_linux_deb_pins_xz_data_archive(self) -> None:
        builder = (
            REPOSITORY_ROOT / "platform/linux/build-packages.sh"
        ).read_text(encoding="utf-8")
        self.assertIn(
            'dpkg-deb --root-owner-group -Zxz --build "$deb_root" "$DEB_OUTPUT"',
            builder,
        )


if __name__ == "__main__":
    unittest.main()
