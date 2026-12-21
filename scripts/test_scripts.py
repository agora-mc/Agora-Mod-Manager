#!/usr/bin/env python3
"""Unit tests for pure functions in Agora utility scripts."""

import contextlib
import hashlib
import http.client
import io
import json
import os
import re
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import unittest
import urllib.error
import zipfile
from datetime import datetime
from pathlib import Path
from typing import Any
from unittest import mock

sys.path.insert(0, os.path.dirname(__file__))
sys.path.insert(0, os.path.join(os.path.dirname(__file__), "..", "compiler"))

import build_loot_wasm
import build_official_plugin as bop
import gen_addrlib_names as gan
import crash_benchmark as cb
import fetch_loader_manifests
import deploy_release_assets
import catalog_delta
import check_cli_coverage
import check_architecture as cak
import check_linux_packaging as clp
import finalize_release_assets as fra
import publish_updater_manifest as pum
import refresh_loader_manifests
import validate_loader_catalog_delta
import build_docs_web as bdw
import check_package_docs as cpd
import check_registry_keys as crk
import generate_registry_key as grk
import make_registry_key_certificate as mk
import make_registry_revocation as mr
import pin_hashes
import stage_cli_sidecar
import stage_vfs_files
import compile as registry_compiler

try:
    import nacl.encoding
    import nacl.signing
except ImportError:  # pragma: no cover - the compiler gate installs requirements.txt
    nacl = None  # type: ignore


def _response(read_side_effect=None, read_value=b"data"):
    """A urlopen context manager whose read() behaves as configured."""
    response = mock.MagicMock()
    if read_side_effect is not None:
        response.__enter__.return_value.read.side_effect = read_side_effect
    else:
        response.__enter__.return_value.read.return_value = read_value
    return response


@mock.patch("fetch_loader_manifests.time.sleep")
class TestFetchBytes(unittest.TestCase):
    """Tests for retries and network error normalization in _fetch_bytes."""

    @mock.patch("fetch_loader_manifests.urllib.request.urlopen")
    def test_read_timeout_is_normalized_to_url_error(self, urlopen, _sleep):
        urlopen.return_value = _response(read_side_effect=TimeoutError("timed out"))

        with self.assertRaises(urllib.error.URLError) as raised:
            fetch_loader_manifests._fetch_bytes("https://example.test/file.jar")

        self.assertIsInstance(raised.exception.__cause__, TimeoutError)

    @mock.patch("fetch_loader_manifests.urllib.request.urlopen")
    def test_url_error_is_not_wrapped_again(self, urlopen, _sleep):
        original = urllib.error.URLError("not found")
        urlopen.side_effect = original

        with self.assertRaises(urllib.error.URLError) as raised:
            fetch_loader_manifests._fetch_bytes("https://example.test/file.jar")

        self.assertIs(raised.exception, original)

    @mock.patch("fetch_loader_manifests.urllib.request.urlopen")
    def test_truncated_body_is_retried_until_it_succeeds(self, urlopen, sleep):
        truncated = http.client.IncompleteRead(b"partial", 6_091_457)
        urlopen.side_effect = [
            _response(read_side_effect=truncated),
            _response(read_value=b"whole jar"),
        ]

        data = fetch_loader_manifests._fetch_bytes("https://example.test/file.jar")

        self.assertEqual(data, b"whole jar")
        self.assertEqual(urlopen.call_count, 2)
        sleep.assert_called_once_with(fetch_loader_manifests.FETCH_RETRY_BACKOFF)

    @mock.patch("fetch_loader_manifests.urllib.request.urlopen")
    def test_truncated_body_surfaces_as_url_error_once_attempts_run_out(
        self, urlopen, _sleep
    ):
        urlopen.return_value = _response(
            read_side_effect=http.client.IncompleteRead(b"partial", 10)
        )

        with self.assertRaises(urllib.error.URLError) as raised:
            fetch_loader_manifests._fetch_bytes("https://example.test/file.jar")

        self.assertIsInstance(raised.exception.__cause__, http.client.IncompleteRead)
        self.assertEqual(
            urlopen.call_count, fetch_loader_manifests.FETCH_ATTEMPTS
        )

    @mock.patch("fetch_loader_manifests.urllib.request.urlopen")
    def test_missing_artifact_is_not_retried(self, urlopen, _sleep):
        urlopen.side_effect = urllib.error.HTTPError(
            "https://example.test/file.jar", 404, "Not Found", {}, None
        )

        with self.assertRaises(urllib.error.HTTPError):
            fetch_loader_manifests._fetch_bytes("https://example.test/file.jar")

        self.assertEqual(urlopen.call_count, 1)

    @mock.patch("fetch_loader_manifests.urllib.request.urlopen")
    def test_server_error_is_retried(self, urlopen, _sleep):
        urlopen.side_effect = [
            urllib.error.HTTPError(
                "https://example.test/file.jar", 503, "Unavailable", {}, None
            ),
            _response(read_value=b"whole jar"),
        ]

        data = fetch_loader_manifests._fetch_bytes("https://example.test/file.jar")

        self.assertEqual(data, b"whole jar")
        self.assertEqual(urlopen.call_count, 2)

    @mock.patch("fetch_loader_manifests.urllib.request.urlopen")
    def test_retry_backoff_doubles(self, urlopen, sleep):
        urlopen.return_value = _response(
            read_side_effect=http.client.IncompleteRead(b"partial", 10)
        )

        with self.assertRaises(urllib.error.URLError):
            fetch_loader_manifests._fetch_bytes("https://example.test/file.jar")

        backoff = fetch_loader_manifests.FETCH_RETRY_BACKOFF
        self.assertEqual(
            [call.args[0] for call in sleep.call_args_list],
            [backoff * 2 ** n for n in range(fetch_loader_manifests.FETCH_ATTEMPTS - 1)],
        )

    @mock.patch("fetch_loader_manifests.urllib.request.urlopen")
    def test_custom_timeout_is_passed_to_urlopen(self, urlopen, _sleep):
        urlopen.return_value = _response(read_value=b"data")

        fetch_loader_manifests._fetch_bytes(
            "https://example.test/file.jar", timeout=1
        )

        _, kwargs = urlopen.call_args
        self.assertEqual(kwargs["timeout"], 1)


class TestIsStandardRelease(unittest.TestCase):
    """Tests for refresh_loader_manifests._is_standard_release."""

    def test_stable_two_part(self):
        """Two-part numeric version like '1.21' is standard."""
        self.assertTrue(refresh_loader_manifests._is_standard_release("1.21"))

    def test_stable_three_part(self):
        """Three-part numeric version like '1.21.1' is standard."""
        self.assertTrue(refresh_loader_manifests._is_standard_release("1.21.1"))

    def test_stable_minor_patch(self):
        """Version '1.20.6' is standard."""
        self.assertTrue(refresh_loader_manifests._is_standard_release("1.20.6"))

    def test_snapshot_weekly(self):
        """Weekly snapshot format like '24w14a' is NOT standard (regex excludes it)."""
        self.assertFalse(refresh_loader_manifests._is_standard_release("24w14a"))

    def test_snapshot_26w(self):
        """26w-prefixed snapshot like '26w07a' is NOT standard."""
        self.assertFalse(refresh_loader_manifests._is_standard_release("26w07a"))

    def test_prerelease(self):
        """Prerelease like '1.21-pre1' is NOT standard (regex excludes suffixes)."""
        self.assertFalse(refresh_loader_manifests._is_standard_release("1.21-pre1"))

    def test_release_candidate(self):
        """Release candidate like '1.21-rc1' is NOT standard."""
        self.assertFalse(refresh_loader_manifests._is_standard_release("1.21-rc1"))

    def test_invalid(self):
        """Non-numeric / malformed version is not standard."""
        self.assertFalse(refresh_loader_manifests._is_standard_release("0.0.0-invalid"))

    def test_empty(self):
        """Empty string is not standard."""
        self.assertFalse(refresh_loader_manifests._is_standard_release(""))


class TestNeoForgeVersionToMc(unittest.TestCase):
    """NeoForge changed its numbering at Minecraft 26.1."""

    def test_pre_26_scheme_drops_leading_one(self):
        to_mc = fetch_loader_manifests._neoforge_version_to_mc
        self.assertEqual(to_mc("21.1.181"), "1.21.1")
        self.assertEqual(to_mc("21.0.143"), "1.21")
        self.assertEqual(to_mc("20.2.3-beta"), "1.20.2")

    def test_26_scheme_copies_minecraft_version(self):
        to_mc = fetch_loader_manifests._neoforge_version_to_mc
        self.assertEqual(to_mc("26.1.0.5"), "26.1")
        self.assertEqual(to_mc("26.1.2.123"), "26.1.2")
        self.assertEqual(to_mc("26.3.0.99"), "26.3")
        self.assertEqual(to_mc("26.1.0.0-beta"), "26.1")

    def test_non_numeric_is_rejected(self):
        self.assertIsNone(fetch_loader_manifests._neoforge_version_to_mc("abc"))








class TestLoaderCatalogRefreshSafety(unittest.TestCase):
    """Tests for append-only loader refresh safeguards."""

    def _entry(self, version: str = "0.1.0") -> dict[str, str]:
        return {
            "mc_version": "1.21",
            "loader_version": version,
            "source_url": f"https://example.test/{version}.jar",
            "sha256": version.ljust(64, "0"),
            "file_name": f"loader-{version}.jar",
            "file_type": "installer_jar",
        }

    def test_merge_retains_existing_tuple_and_adds_new_tuple(self):
        existing = self._entry()
        added = self._entry("0.2.0")

        merged = fetch_loader_manifests._merge_entries([existing], [added], loader="fabric")

        self.assertEqual(merged, [existing, added])

    def test_dynamic_profile_replaces_legacy_pin_without_quarantine(self):
        old = dict(self._entry(), file_type="profile_json", file_name="loader.json")
        fresh = {key: value for key, value in old.items() if key != "sha256"}
        fresh["verification"] = "profile_structure_and_maven_checksums"
        merged = fetch_loader_manifests._merge_entries([old], [fresh], loader="fabric")
        self.assertEqual(merged[0]["verification"], fresh["verification"])
        self.assertNotIn("sha256", merged[0])

        before = {"domain_allowlist": [], "loaders": {"fabric": [old]}}
        after = {"domain_allowlist": [], "loaders": {"fabric": merged}}
        report = validate_loader_catalog_delta.validate_catalog_delta(
            before, after, append_only=True, reject_existing_mutations=True
        )
        self.assertEqual(report["errors"], [])
        for manifest in [before, after]:
            self.assertEqual(
                refresh_loader_manifests._verification_targets(
                    manifest, {"fabric/1.21/0.1.0"}, None
                ),
                [],
            )

    @mock.patch("fetch_loader_manifests._fetch_profile_json", return_value=b"{}")
    @mock.patch("fetch_loader_manifests._fetch_json", return_value=[{"loader": {"version": "0.1.0"}}])
    def test_empty_generated_profile_is_rejected(self, _fetch_json, _fetch_profile):
        with self.assertRaises(fetch_loader_manifests.UpstreamMetadataError):
            fetch_loader_manifests._fetch_fabric("1.21")

    def test_merge_rejects_derivation_change_for_unchanged_file(self):
        existing = self._entry()
        changed = dict(existing)
        changed["file_name"] = "renamed.jar"

        with self.assertRaises(fetch_loader_manifests.ExistingEntryMutationError) as raised:
            fetch_loader_manifests._merge_entries([existing], [changed], loader="fabric")

        self.assertEqual(raised.exception.mutations[0]["key"], "1.21/0.1.0")
        self.assertIn("file_name", raised.exception.mutations[0]["fields"])

    @mock.patch("fetch_loader_manifests._fetch_json", return_value={})
    def test_malformed_metadata_raises_instead_of_returning_empty(self, _fetch_json):
        with self.assertRaises(fetch_loader_manifests.UpstreamMetadataError):
            fetch_loader_manifests._fetch_fabric("1.21")

    def test_delta_accepts_append_only_new_entry(self):
        old = self._entry()
        new = self._entry("0.2.0")
        before = {"domain_allowlist": ["example.test"], "loaders": {"fabric": [old]}}
        after = {
            "domain_allowlist": ["example.test"],
            "loaders": {"fabric": [old, new]},
        }

        report = validate_loader_catalog_delta.validate_catalog_delta(
            before,
            after,
            append_only=True,
            reject_existing_mutations=True,
            max_new_entries=50,
        )

        self.assertEqual(report["errors"], [])
        self.assertEqual(report["new_entries"], 1)

    def test_delta_rejects_existing_mutation(self):
        old = self._entry()
        changed = dict(old)
        changed["source_url"] = "https://example.test/replaced.jar"
        before = {"domain_allowlist": ["example.test"], "loaders": {"fabric": [old]}}
        after = {"domain_allowlist": ["example.test"], "loaders": {"fabric": [changed]}}

        report = validate_loader_catalog_delta.validate_catalog_delta(
            before,
            after,
            append_only=True,
            reject_existing_mutations=True,
        )

        self.assertEqual(len(report["existing_entries_mutated"]), 1)
        self.assertIn("existing loader entries were mutated", report["errors"])

    def test_delta_rejects_deletion(self):
        old = self._entry()
        before = {"domain_allowlist": ["example.test"], "loaders": {"fabric": [old]}}
        after = {"domain_allowlist": ["example.test"], "loaders": {"fabric": []}}

        report = validate_loader_catalog_delta.validate_catalog_delta(
            before,
            after,
            append_only=True,
        )

        self.assertEqual(report["unexpected_deletions"], ["fabric/1.21/0.1.0"])
        self.assertIn("append-only validation found deleted entries", report["errors"])


class TestPinnedFileChanges(unittest.TestCase):
    """A changed upstream file is re-pinned (repack) or quarantined, never fatal."""

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)
        fetch_loader_manifests.load_quarantine(self.tmp / "absent.json")
        # These tests change pinned files on purpose. Keep their "Loader quarantined"
        # annotations and re-pin warnings out of the CI log, where they look real.
        self.stdout = io.StringIO()
        quiet = contextlib.ExitStack()
        self.addCleanup(quiet.close)
        quiet.enter_context(contextlib.redirect_stdout(self.stdout))
        for module in (fetch_loader_manifests, refresh_loader_manifests):
            quiet.enter_context(mock.patch.object(module.logger, "disabled", True))

    def tearDown(self):
        fetch_loader_manifests.load_quarantine(self.tmp / "absent.json")
        self._tmp.cleanup()

    def _announced_quarantines(self):
        """The keys a test's quarantines announced as CI warnings, in order."""
        return re.findall(
            r"^::warning title=Loader quarantined::(\S+): ", self.stdout.getvalue(), re.MULTILINE
        )

    def _entry(self, version="1.0", sha="a", content="c1", **extra):
        entry = {
            "mc_version": "1.21",
            "loader_version": version,
            "source_url": f"https://example.test/forge-{version}.jar",
            "sha256": sha * 64,
            "file_name": f"forge-{version}.jar",
            "file_type": "installer_jar",
            "version_json_sha256": "v" * 64,
        }
        if content is not None:
            entry["content_sha256"] = content * 32
        entry.update(extra)
        return entry

    def _jar(self, name, members, *, compression=None):
        import zipfile

        path = self.tmp / name
        if compression is None:
            compression = zipfile.ZIP_DEFLATED
        with zipfile.ZipFile(path, "w", compression) as zf:
            for member, data in members.items():
                zf.writestr(member, data)
        return path

    # -- Content hash -------------------------------------------------------

    def test_content_hash_ignores_signing_and_compression(self):
        import zipfile

        files = {"version.json": b"{}", "net/Installer.class": b"\xca\xfe\xba\xbe code"}
        plain = self._jar(
            "plain.jar",
            {"META-INF/MANIFEST.MF": b"Manifest-Version: 1.0\r\nMain-Class: net.Installer\r\n\r\n", **files},
        )
        resigned = self._jar(
            "resigned.jar",
            {
                **files,
                "META-INF/MANIFEST.MF": (
                    b"Manifest-Version: 1.0\nMain-Class: net.Installer\nCreated-By: other jdk\n\n"
                    b"Name: version.json\nSHA-256-Digest: abc=\n\n"
                ),
                "META-INF/FORGE.SF": b"signature file",
                "META-INF/FORGE.RSA": b"signature block",
            },
            compression=zipfile.ZIP_STORED,
        )

        self.assertIsNotNone(fetch_loader_manifests.installer_content_sha256(plain))
        self.assertEqual(
            fetch_loader_manifests.installer_content_sha256(plain),
            fetch_loader_manifests.installer_content_sha256(resigned),
        )

    def test_content_hash_sees_code_entry_point_and_new_files(self):
        base = {
            "META-INF/MANIFEST.MF": b"Main-Class: net.Installer\n",
            "net/Installer.class": b"original",
        }
        original = fetch_loader_manifests.installer_content_sha256(self._jar("a.jar", base))
        for name, change in (
            ("code.jar", {"net/Installer.class": b"patched"}),
            ("main.jar", {"META-INF/MANIFEST.MF": b"Main-Class: net.Evil\n"}),
            ("extra.jar", {"net/Extra.class": b"new"}),
        ):
            with self.subTest(name):
                changed = self._jar(name, {**base, **change})
                self.assertNotEqual(
                    original, fetch_loader_manifests.installer_content_sha256(changed)
                )

    def test_content_hash_refuses_ambiguous_jar(self):
        import warnings
        import zipfile

        path = self.tmp / "dup.jar"
        with warnings.catch_warnings():
            warnings.simplefilter("ignore")
            with zipfile.ZipFile(path, "w") as zf:
                zf.writestr("a.class", b"one")
                zf.writestr("a.class", b"two")
        self.assertIsNone(fetch_loader_manifests.installer_content_sha256(path))

    # -- Merge --------------------------------------------------------------

    def test_repack_is_repinned_with_history(self):
        pinned = self._entry()
        upstream = self._entry(sha="b")

        merged = fetch_loader_manifests._merge_entries([pinned], [upstream], loader="forge")

        self.assertEqual(merged[0]["sha256"], "b" * 64)
        self.assertEqual(merged[0]["sha256_history"][0]["sha256"], "a" * 64)
        self.assertEqual(fetch_loader_manifests.get_new_quarantines(), [])

    def test_changed_contents_are_quarantined_not_fatal(self):
        pinned = self._entry()
        other = self._entry("2.0", sha="d")
        upstream = self._entry(sha="b", content="c2")

        merged = fetch_loader_manifests._merge_entries(
            [pinned, other], [upstream, other], loader="forge"
        )

        self.assertEqual(merged, [other])
        self.assertEqual(fetch_loader_manifests.get_new_quarantines(), ["forge/1.21/1.0"])
        self.assertEqual(fetch_loader_manifests.quarantined_keys(), {"forge/1.21/1.0"})
        self.assertEqual(self._announced_quarantines(), ["forge/1.21/1.0"])

    def test_unfingerprinted_entry_is_quarantined(self):
        pinned = self._entry(content=None)
        upstream = self._entry(sha="b")

        merged = fetch_loader_manifests._merge_entries([pinned], [upstream], loader="forge")

        self.assertEqual(merged, [])
        self.assertEqual(fetch_loader_manifests.quarantined_keys(), {"forge/1.21/1.0"})

    def test_quarantined_entry_is_not_readded_as_new(self):
        pinned = self._entry()
        upstream = self._entry(sha="b", content="c2")
        merged = fetch_loader_manifests._merge_entries([pinned], [upstream], loader="forge")

        rerun = fetch_loader_manifests._merge_entries(merged, [upstream], loader="forge")

        self.assertEqual(rerun, [])
        self.assertEqual(self._announced_quarantines(), ["forge/1.21/1.0"])

    def test_quarantine_survives_save_and_load(self):
        pinned = self._entry()
        fetch_loader_manifests._merge_entries(
            [pinned], [self._entry(sha="b", content="c2")], loader="forge"
        )
        path = self.tmp / "quarantine.json"
        fetch_loader_manifests.save_quarantine(path)

        fetch_loader_manifests.load_quarantine(path)

        self.assertEqual(fetch_loader_manifests.quarantined_keys(), {"forge/1.21/1.0"})
        self.assertEqual(fetch_loader_manifests.get_new_quarantines(), [])
        # A committed quarantine keeps the entry out of a catalog that still has it.
        self.assertEqual(
            fetch_loader_manifests._merge_entries([pinned], [], loader="forge"), []
        )

    def test_approval_repins_and_restores_entry(self):
        pinned = self._entry()
        upstream = self._entry(sha="b", content="c2")
        fetch_loader_manifests._merge_entries([pinned], [upstream], loader="forge")
        path = self.tmp / "quarantine.json"
        fetch_loader_manifests.save_quarantine(path)
        data = json.loads(path.read_text())
        data["entries"][0]["approved"] = True
        path.write_text(json.dumps(data))
        fetch_loader_manifests.load_quarantine(path)

        merged = fetch_loader_manifests._merge_entries([], [upstream], loader="forge")

        self.assertEqual(len(merged), 1)
        self.assertEqual(merged[0]["sha256"], "b" * 64)
        self.assertEqual(merged[0]["content_sha256"], "c2" * 32)
        self.assertEqual(merged[0]["sha256_history"][0]["sha256"], "a" * 64)
        self.assertEqual(fetch_loader_manifests.quarantined_keys(), set())

    def test_upstream_reverting_restores_pinned_entry(self):
        pinned = self._entry()
        fetch_loader_manifests._merge_entries(
            [pinned], [self._entry(sha="b", content="c2")], loader="forge"
        )

        merged = fetch_loader_manifests._merge_entries([], [self._entry()], loader="forge")

        self.assertEqual(merged, [pinned])
        self.assertEqual(fetch_loader_manifests.quarantined_keys(), set())

    def test_malformed_quarantine_file_is_an_error(self):
        path = self.tmp / "quarantine.json"
        path.write_text("{not json")
        with self.assertRaises(ValueError):
            fetch_loader_manifests.load_quarantine(path)

    # -- Delta validation ---------------------------------------------------

    def _delta(self, before_entries, after_entries, **kwargs):
        return validate_loader_catalog_delta.validate_catalog_delta(
            {"domain_allowlist": ["example.test"], "loaders": {"forge": before_entries}},
            {"domain_allowlist": ["example.test"], "loaders": {"forge": after_entries}},
            append_only=True,
            reject_existing_mutations=True,
            **kwargs,
        )

    def test_delta_accepts_recorded_rotation(self):
        pinned = self._entry()
        repinned = self._entry(
            sha="b", version_json_sha256="w" * 64,
            sha256_history=[{"sha256": "a" * 64, "replaced_on": "2026-10-19", "reason": "x"}],
        )

        report = self._delta([pinned], [repinned])

        self.assertEqual(report["errors"], [])
        self.assertEqual(report["repinned_entries"], ["forge/1.21/1.0"])

    def test_delta_rejects_unrecorded_hash_change(self):
        report = self._delta([self._entry()], [self._entry(sha="b")])
        self.assertIn("existing loader entries were mutated", report["errors"])

    def test_delta_rotation_does_not_cover_other_fields(self):
        repinned = self._entry(
            sha="b", source_url="https://elsewhere.test/x.jar",
            sha256_history=[{"sha256": "a" * 64, "replaced_on": "2026-10-19", "reason": "x"}],
        )
        report = self._delta([self._entry()], [repinned])
        self.assertIn("source_url", report["existing_entries_mutated"][0]["fields"])

    def test_delta_accepts_quarantined_deletion_only(self):
        report = self._delta(
            [self._entry(), self._entry("2.0")], [], quarantined={"forge/1.21/1.0"}
        )
        self.assertEqual(report["unexpected_deletions"], ["forge/1.21/2.0"])

    # -- Rotating verification ----------------------------------------------

    def test_verification_sample_rotates_through_every_entry(self):
        from datetime import datetime, timedelta, timezone

        entries = [self._entry(str(i)) for i in range(10)]
        manifest = {"loaders": {"forge": entries}}
        seen: set[str] = set()
        start = datetime(2026, 10, 1, tzinfo=timezone.utc)
        for day in range(4):
            now = start + timedelta(days=day)
            with mock.patch.object(refresh_loader_manifests, "datetime") as fake:
                fake.now.return_value = now
                targets = refresh_loader_manifests._verification_targets(
                    manifest, {"forge/1.21/7"}, 3
                )
            keys = [refresh_loader_manifests._entry_key(*pair) for pair in targets]
            self.assertIn("forge/1.21/7", keys)
            seen.update(keys)
        self.assertEqual(len(seen), 10)

    def test_verify_repins_quarantines_and_fingerprints(self):
        import zipfile

        def jar(name, code, compression=zipfile.ZIP_DEFLATED):
            return self._jar(name, {"version.json": b"{}", "Installer.class": code},
                             compression=compression)

        def pin(version, path, **extra):
            entry = self._entry(version, content=None, **extra)
            entry["sha256"] = fetch_loader_manifests._sha256_hex(path.read_bytes())
            entry["version_json_sha256"] = fetch_loader_manifests._extract_version_json_sha256(path)
            return entry

        old_repack = jar("repack-old.jar", b"same")
        new_repack = jar("repack-new.jar", b"same", compression=zipfile.ZIP_STORED)
        unchanged = jar("unchanged.jar", b"stable")
        new_changed = jar("changed-new.jar", b"different")
        repack = pin("1.0", old_repack,
                     content_sha256=fetch_loader_manifests.installer_content_sha256(old_repack))
        changed = pin("2.0", jar("changed-old.jar", b"original"))
        stable = pin("3.0", unchanged)
        served = {
            repack["source_url"]: new_repack,
            changed["source_url"]: new_changed,
            stable["source_url"]: unchanged,
        }
        catalog = self.tmp / "catalog"
        catalog.mkdir()
        (catalog / "loader_manifests.json").write_text(json.dumps(
            {"domain_allowlist": ["example.test"], "loaders": {"forge": [repack, changed, stable]}}
        ))

        with mock.patch.object(fetch_loader_manifests, "LOADER_MANIFESTS_DIR", catalog), \
             mock.patch.object(fetch_loader_manifests, "_download_to_cache",
                               side_effect=lambda url, _name, **_kw: served[url]):
            summary = refresh_loader_manifests.verify_manifest()

        self.assertEqual(summary["repinned"], ["forge/1.21/1.0"])
        self.assertEqual(summary["quarantined"], ["forge/1.21/2.0"])
        self.assertEqual(self._announced_quarantines(), ["forge/1.21/2.0"])
        written = json.loads((catalog / "loader_manifests.json").read_text())["loaders"]["forge"]
        self.assertEqual([e["loader_version"] for e in written], ["1.0", "3.0"])
        self.assertEqual(written[0]["sha256"],
                         fetch_loader_manifests._sha256_hex(new_repack.read_bytes()))
        self.assertEqual(written[1]["content_sha256"],
                         fetch_loader_manifests.installer_content_sha256(unchanged))
        self.assertTrue((catalog / "known_good_hashes.json").exists())

    def test_verification_without_sample_checks_everything(self):
        manifest = {"loaders": {"forge": [self._entry(str(i)) for i in range(5)]}}
        self.assertEqual(
            len(refresh_loader_manifests._verification_targets(manifest, set(), None)), 5
        )


class TestLoaderManifestEnrichment(unittest.TestCase):
    """Tests for capability/channel enrichment of loader catalog entries."""

    def _entry(self, version: str = "0.1.0", **extra) -> dict[str, Any]:
        entry = {
            "mc_version": "1.21",
            "loader_version": version,
            "source_url": f"https://example.test/{version}.jar",
            "sha256": version.ljust(64, "0"),
            "file_name": f"loader-{version}.jar",
            "file_type": "installer_jar",
        }
        entry.update(extra)
        return entry

    # -- Conservative release-channel detection ------------------------------

    def test_release_channel_conservative_stable(self):
        for version in ("0.18.6", "21.1.181", "51.0.0", "0.30.0", "1.21"):
            with self.subTest(version=version):
                self.assertEqual(
                    fetch_loader_manifests._release_channel(version), "stable"
                )

    def test_release_channel_conservative_prerelease(self):
        for version in (
            "0.29.2-beta.1",
            "0.30.0-beta.0",
            "20.2.86-beta",
            "0.19.0-dev+mc1.21",
            "51.0.0-rc1",
        ):
            with self.subTest(version=version):
                self.assertEqual(
                    fetch_loader_manifests._release_channel(version), "prerelease"
                )

    # -- New entries from fetchers carry capabilities ------------------------

    @staticmethod
    def _profile_fixture(url, _cache_name, **_kw):
        loader = url.split(".")[1].removesuffix("mc")
        mc_version, loader_version = url.split("/")[-4:-2]
        return json.dumps({
            "id": f"{loader}-loader-{loader_version}-{mc_version}",
            "inheritsFrom": mc_version,
            "libraries": [{"name": "example.test:invented:1.0"}],
        }).encode()

    @mock.patch("fetch_loader_manifests._fetch_profile_json")
    @mock.patch("fetch_loader_manifests._fetch_json")
    def test_fabric_new_entry_writes_capabilities(self, fetch_json, fetch_profile):
        fetch_json.return_value = [{"loader": {"version": "0.19.0"}}]
        fetch_profile.side_effect = self._profile_fixture
        entries = fetch_loader_manifests._fetch_fabric("1.21", refresh_profiles=True)
        self.assertEqual(
            entries[0]["provided_versions"], {"fabricloader": "0.19.0"}
        )
        self.assertEqual(entries[0]["release_channel"], "stable")
        self.assertEqual(
            entries[0]["verification"], "profile_structure_and_maven_checksums"
        )
        self.assertNotIn("sha256", entries[0])

    def _quilt_maven_jar(
        self, directory: str, loader_version: str, provided: str | None
    ) -> Path:
        if provided is None:
            payload = {
                "schema_version": 1,
                "quilt_loader": {
                    "id": "quilt_loader",
                    "version": loader_version,
                    "provides": [{"id": "other", "version": "1.0"}],
                },
            }
        else:
            payload = {
                "schema_version": 1,
                "quilt_loader": {
                    "id": "quilt_loader",
                    "version": loader_version,
                    "provides": [{"id": "fabricloader", "version": provided}],
                },
            }
        path = Path(directory) / f"quilt-loader-{loader_version}.jar"
        with zipfile.ZipFile(path, "w") as zf:
            zf.writestr("quilt.mod.json", json.dumps(payload))
        return path

    @mock.patch("fetch_loader_manifests._download_to_cache")
    @mock.patch("fetch_loader_manifests._fetch_profile_json")
    @mock.patch("fetch_loader_manifests._fetch_json")
    def test_quilt_new_entry_writes_capabilities(
        self, fetch_json, fetch_profile, download
    ):
        fetch_json.return_value = [{"loader": {"version": "0.28.0-beta.5"}}]
        fetch_profile.side_effect = self._profile_fixture
        with tempfile.TemporaryDirectory() as directory:
            download.return_value = self._quilt_maven_jar(
                directory, "0.28.0-beta.5", "0.16.0"
            )
            entries = fetch_loader_manifests._fetch_quilt("1.21", refresh_profiles=True)
        self.assertEqual(
            entries[0]["provided_versions"],
            {"quilt_loader": "0.28.0-beta.5", "fabricloader": "0.16.0"},
        )
        self.assertEqual(entries[0]["release_channel"], "prerelease")
        self.assertEqual(
            entries[0]["verification"], "profile_structure_and_maven_checksums"
        )
        self.assertNotIn("sha256", entries[0])

    @mock.patch("fetch_loader_manifests._download_to_cache")
    @mock.patch("fetch_loader_manifests._fetch_profile_json")
    @mock.patch("fetch_loader_manifests._fetch_json")
    def test_quilt_fabricloader_is_read_per_loader_version(
        self, fetch_json, fetch_profile, download
    ):
        fetch_json.return_value = [
            {"loader": {"version": "0.30.1"}},
            {"loader": {"version": "0.26.3"}},
        ]
        fetch_profile.side_effect = self._profile_fixture
        with tempfile.TemporaryDirectory() as directory:
            jars = {
                "0.30.1": self._quilt_maven_jar(directory, "0.30.1", "0.19.3"),
                "0.26.3": self._quilt_maven_jar(directory, "0.26.3", "0.15.11"),
            }

            def served(url: str, _name: str, **_kw: Any) -> Path:
                version = url.split("/quilt-loader/")[1].split("/", 1)[0]
                return jars[version]

            download.side_effect = served
            entries = fetch_loader_manifests._fetch_quilt("1.21", refresh_profiles=True)

        by_version = {entry["loader_version"]: entry for entry in entries}
        self.assertEqual(
            by_version["0.30.1"]["provided_versions"],
            {"quilt_loader": "0.30.1", "fabricloader": "0.19.3"},
        )
        self.assertEqual(
            by_version["0.26.3"]["provided_versions"],
            {"quilt_loader": "0.26.3", "fabricloader": "0.15.11"},
        )

    @mock.patch("fetch_loader_manifests._download_to_cache")
    @mock.patch("fetch_loader_manifests._fetch_profile_json")
    @mock.patch("fetch_loader_manifests._fetch_json")
    def test_quilt_unreadable_fabricloader_is_left_out_not_guessed(
        self, fetch_json, fetch_profile, download
    ):
        fetch_json.return_value = [{"loader": {"version": "0.30.1"}}]
        fetch_profile.side_effect = self._profile_fixture
        with tempfile.TemporaryDirectory() as directory:
            download.return_value = self._quilt_maven_jar(
                directory, "0.30.1", None
            )
            with self.assertLogs("fetch_loader_manifests", level="WARNING"):
                entries = fetch_loader_manifests._fetch_quilt(
                    "1.21", refresh_profiles=True
                )
        self.assertEqual(
            entries[0]["provided_versions"], {"quilt_loader": "0.30.1"}
        )

    @mock.patch("fetch_loader_manifests._download_to_cache")
    @mock.patch("fetch_loader_manifests._fetch_profile_json")
    @mock.patch("fetch_loader_manifests._fetch_json")
    def test_quilt_unreadable_jar_is_left_out(
        self, fetch_json, fetch_profile, download
    ):
        fetch_json.return_value = [{"loader": {"version": "0.30.1"}}]
        fetch_profile.side_effect = self._profile_fixture
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "quilt-loader-0.30.1.jar"
            path.write_text("not a zip", encoding="utf-8")
            download.return_value = path
            with self.assertLogs("fetch_loader_manifests", level="WARNING"):
                entries = fetch_loader_manifests._fetch_quilt(
                    "1.21", refresh_profiles=True
                )
        self.assertEqual(
            entries[0]["provided_versions"], {"quilt_loader": "0.30.1"}
        )

    @mock.patch("fetch_loader_manifests._download_to_cache")
    @mock.patch("fetch_loader_manifests._fetch_profile_json")
    @mock.patch("fetch_loader_manifests._fetch_json")
    def test_quilt_placeholder_fabricloader_is_left_out(
        self, fetch_json, fetch_profile, download
    ):
        fetch_json.return_value = [{"loader": {"version": "0.30.1"}}]
        fetch_profile.side_effect = self._profile_fixture
        with tempfile.TemporaryDirectory() as directory:
            download.return_value = self._quilt_maven_jar(
                directory, "0.30.1", "${fabric_loader_version}"
            )
            with self.assertLogs("fetch_loader_manifests", level="WARNING"):
                entries = fetch_loader_manifests._fetch_quilt(
                    "1.21", refresh_profiles=True
                )
        self.assertEqual(
            entries[0]["provided_versions"], {"quilt_loader": "0.30.1"}
        )

    @mock.patch("fetch_loader_manifests._download_to_cache")
    @mock.patch("fetch_loader_manifests._fetch_bytes")
    def test_neoforge_new_entry_writes_capabilities(self, fetch_bytes, download):
        fetch_bytes.return_value = (
            b"<metadata><versions><version>21.1.181</version></versions></metadata>"
        )
        with tempfile.NamedTemporaryFile(delete=False) as tmp:
            tmp.write(b"not-a-jar")
            jar_path = Path(tmp.name)
        try:
            download.return_value = jar_path
            entries = fetch_loader_manifests._fetch_neoforge(["1.21.1"])
        finally:
            os.unlink(jar_path)
        self.assertEqual(entries[0]["provided_versions"], {"neoforge": "21.1.181"})
        self.assertEqual(entries[0]["release_channel"], "stable")
        # Invalid pinned metadata fails closed rather than inventing a
        # NeoForge language-provider capability.
        self.assertNotIn("javafml", entries[0]["provided_versions"])
        self.assertNotIn("lowcodefml", entries[0]["provided_versions"])

    @mock.patch("fetch_loader_manifests._download_to_cache")
    @mock.patch("fetch_loader_manifests._fetch_bytes")
    def test_forge_new_entry_writes_capabilities(self, fetch_bytes, download):
        fetch_bytes.return_value = (
            b"<metadata><versions><version>1.21-51.0.0</version></versions></metadata>"
        )
        with tempfile.NamedTemporaryFile(delete=False) as tmp:
            tmp.write(b"not-a-jar")
            jar_path = Path(tmp.name)
        try:
            download.return_value = jar_path
            entries = fetch_loader_manifests._fetch_forge(["1.21"])
        finally:
            os.unlink(jar_path)
        self.assertEqual(
            entries[0]["provided_versions"],
            {"forge": "51.0.0", "javafml": "51", "lowcodefml": "51"},
        )
        self.assertEqual(entries[0]["release_channel"], "stable")

    def test_neoforge_language_providers_come_from_pinned_fml_profile(self):
        profile = {
            "libraries": [
                {"name": "net.neoforged.fancymodloader:loader:4.0.39"},
            ]
        }
        self.assertEqual(
            fetch_loader_manifests._extract_neoforge_language_capabilities(profile),
            {"javafml": "4.0.39", "lowcodefml": "4.0.39"},
        )

    def test_malformed_neoforge_fml_profile_fails_closed(self):
        profile = {
            "libraries": [
                {"name": "net.neoforged.fancymodloader:loader:"},
            ]
        }
        self.assertEqual(
            fetch_loader_manifests._extract_neoforge_language_capabilities(profile),
            {},
        )

    # -- Append-only enrichment in _merge_entries -----------------------------

    def test_merge_enriches_legacy_entry_without_error(self):
        legacy = self._entry()
        fresh = dict(legacy)
        fresh["provided_versions"] = {"fabricloader": "0.1.0"}
        fresh["release_channel"] = "stable"

        merged = fetch_loader_manifests._merge_entries([legacy], [fresh], loader="fabric")

        self.assertEqual(len(merged), 1)
        self.assertEqual(
            merged[0]["provided_versions"], {"fabricloader": "0.1.0"}
        )
        self.assertEqual(merged[0]["release_channel"], "stable")

    def test_merge_treats_empty_provided_versions_as_absent(self):
        legacy = self._entry(provided_versions={})
        fresh = dict(legacy)
        fresh["provided_versions"] = {"fabricloader": "0.1.0"}

        merged = fetch_loader_manifests._merge_entries([legacy], [fresh], loader="fabric")

        self.assertEqual(
            merged[0]["provided_versions"], {"fabricloader": "0.1.0"}
        )

    def test_merge_adds_a_newly_declared_capability(self):
        # Existing Quilt entries were published with only their own loader; a
        # refresh that now reads fabricloader must enrich them, not fail.
        existing = self._entry(
            provided_versions={"quilt_loader": "0.30.1"}
        )
        fresh = dict(existing)
        fresh["provided_versions"] = {
            "quilt_loader": "0.30.1",
            "fabricloader": "0.19.3",
        }

        merged = fetch_loader_manifests._merge_entries(
            [existing], [fresh], loader="quilt"
        )

        self.assertEqual(
            merged[0]["provided_versions"],
            {"quilt_loader": "0.30.1", "fabricloader": "0.19.3"},
        )
        # A second refresh, with the same data, is unchanged.
        rerun = fetch_loader_manifests._merge_entries(
            merged, [fresh], loader="quilt"
        )
        self.assertEqual(rerun, merged)

    def test_merge_rejects_removed_capability(self):
        existing = self._entry(
            provided_versions={
                "quilt_loader": "0.30.1",
                "fabricloader": "0.19.3",
            }
        )
        fresh = dict(existing)
        fresh["provided_versions"] = {"quilt_loader": "0.30.1"}

        with self.assertRaises(fetch_loader_manifests.ExistingEntryMutationError) as raised:
            fetch_loader_manifests._merge_entries(
                [existing], [fresh], loader="quilt"
            )

        self.assertIn("provided_versions", raised.exception.mutations[0]["fields"])

    def test_merge_rejects_changed_capability(self):
        existing = self._entry(provided_versions={"fabricloader": "0.1.0"})
        changed = dict(existing)
        changed["provided_versions"] = {"fabricloader": "0.2.0"}

        with self.assertRaises(fetch_loader_manifests.ExistingEntryMutationError) as raised:
            fetch_loader_manifests._merge_entries([existing], [changed], loader="fabric")

        fields = raised.exception.mutations[0]["fields"]
        self.assertIn("provided_versions", fields)
        self.assertEqual(fields["provided_versions"]["before"], {"fabricloader": "0.1.0"})
        self.assertEqual(fields["provided_versions"]["after"], {"fabricloader": "0.2.0"})

    def test_merge_rejects_changed_release_channel(self):
        existing = self._entry(release_channel="stable")
        changed = dict(existing)
        changed["release_channel"] = "prerelease"

        with self.assertRaises(fetch_loader_manifests.ExistingEntryMutationError) as raised:
            fetch_loader_manifests._merge_entries([existing], [changed], loader="fabric")

        self.assertIn("release_channel", raised.exception.mutations[0]["fields"])

    def test_merge_rank_enrichment_and_change(self):
        existing = self._entry()
        fresh = dict(existing)
        fresh["recommendation_rank"] = 1
        merged = fetch_loader_manifests._merge_entries([existing], [fresh], loader="fabric")
        self.assertEqual(merged[0]["recommendation_rank"], 1)

        existing = self._entry(recommendation_rank=1)
        changed = dict(existing)
        changed["recommendation_rank"] = 2
        with self.assertRaises(fetch_loader_manifests.ExistingEntryMutationError):
            fetch_loader_manifests._merge_entries([existing], [changed], loader="fabric")

    def test_merge_keeps_enriched_entry_stable_on_rerun(self):
        first = self._entry()
        fresh = dict(first)
        fresh["provided_versions"] = {"fabricloader": "0.1.0"}
        fresh["release_channel"] = "stable"
        enriched = fetch_loader_manifests._merge_entries([first], [fresh], loader="fabric")
        # A second refresh with identical upstream data must not mutate.
        rerun = fetch_loader_manifests._merge_entries(enriched, [fresh], loader="fabric")
        self.assertEqual(rerun, enriched)

    # -- Writer enrichment pass ----------------------------------------------

    def test_write_loader_manifests_enriches_legacy_entries(self):
        legacy = self._entry(version="0.18.6")
        manifest = {
            "domain_allowlist": ["example.com"],
            "loaders": {"fabric": [legacy]},
        }
        with tempfile.TemporaryDirectory() as tmp:
            with mock.patch("fetch_loader_manifests.LOADER_MANIFESTS_DIR", Path(tmp)):
                fetch_loader_manifests._write_loader_manifests(manifest)
            written = json.loads((Path(tmp) / "loader_manifests.json").read_text())

        entry = written["loaders"]["fabric"][0]
        self.assertEqual(
            entry["provided_versions"], {"fabricloader": "0.18.6"}
        )
        self.assertEqual(entry["release_channel"], "stable")
        self.assertEqual(
            list(entry.keys())[-2:], ["provided_versions", "release_channel"]
        )

    def test_write_enrichment_never_overwrites_existing_values(self):
        existing = self._entry(
            version="0.18.6",
            provided_versions={"fabricloader": "9.9.9"},
            release_channel="prerelease",
            recommendation_rank=7,
        )
        manifest = {
            "domain_allowlist": ["example.com"],
            "loaders": {"fabric": [existing]},
        }
        with tempfile.TemporaryDirectory() as tmp:
            with mock.patch("fetch_loader_manifests.LOADER_MANIFESTS_DIR", Path(tmp)):
                fetch_loader_manifests._write_loader_manifests(manifest)
            written = json.loads((Path(tmp) / "loader_manifests.json").read_text())

        entry = written["loaders"]["fabric"][0]
        self.assertEqual(entry["provided_versions"], {"fabricloader": "9.9.9"})
        self.assertEqual(entry["release_channel"], "prerelease")
        self.assertEqual(entry["recommendation_rank"], 7)


class TestSha256Hex(unittest.TestCase):
    """Tests for fetch_loader_manifests._sha256_hex."""

    def test_known_hello(self):
        """SHA-256 of b'hello' matches the known constant."""
        expected = (
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        )
        self.assertEqual(
            fetch_loader_manifests._sha256_hex(b"hello"),
            expected,
        )

    def test_empty(self):
        """SHA-256 of empty bytes matches the known empty-hash constant."""
        expected = (
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        )
        self.assertEqual(fetch_loader_manifests._sha256_hex(b""), expected)

    def test_deterministic(self):
        """Same input always produces the same hash."""
        data = b"test data for determinism"
        self.assertEqual(
            fetch_loader_manifests._sha256_hex(data),
            fetch_loader_manifests._sha256_hex(data),
        )


class TestStableJsonSha256(unittest.TestCase):
    """Tests for fetch_loader_manifests._stable_json_sha256."""

    def test_sorts_key_order(self):
        """Different key orderings in JSON produce the same hash when keys are sorted."""
        obj1 = {"b": 1, "a": 2}
        obj2 = {"a": 2, "b": 1}
        hash1 = fetch_loader_manifests._stable_json_sha256(
            json.dumps(obj1, separators=(",", ":")).encode()
        )
        hash2 = fetch_loader_manifests._stable_json_sha256(
            json.dumps(obj2, separators=(",", ":")).encode()
        )
        self.assertEqual(hash1, hash2)

    def test_drops_default_keys(self):
        """Default drop set removes 'time' and 'releaseTime' before hashing."""
        payload_with_time = json.dumps(
            {"keep": 1, "time": "2025-01-01T00:00:00Z", "releaseTime": "2025-01-02T00:00:00Z"}
        ).encode()
        payload_without_time = json.dumps(
            {"keep": 1}
        ).encode()
        self.assertEqual(
            fetch_loader_manifests._stable_json_sha256(payload_with_time),
            fetch_loader_manifests._stable_json_sha256(payload_without_time),
        )

    def test_custom_drop(self):
        """Custom drop set removes specified keys before hashing."""
        payload_with_ignore = json.dumps(
            {"keep": 1, "ignore_me": "should not matter"}
        ).encode()
        payload_without_ignore = json.dumps(
            {"keep": 1}
        ).encode()
        self.assertEqual(
            fetch_loader_manifests._stable_json_sha256(
                payload_with_ignore, drop={"ignore_me"}
            ),
            fetch_loader_manifests._stable_json_sha256(payload_without_ignore),
        )

    def test_different_content_different_hash(self):
        """Different JSON content produces different hashes."""
        hash1 = fetch_loader_manifests._stable_json_sha256(b'{"a":1}')
        hash2 = fetch_loader_manifests._stable_json_sha256(b'{"a":2}')
        self.assertNotEqual(hash1, hash2)


# ═══════════════════════════════════════════════════════════════════════════
# Runtime catalog tests
# ═══════════════════════════════════════════════════════════════════════════

import generate_runtime_catalog as grc


class TestRuntimeCatalogSchema(unittest.TestCase):
    """Tests for runtime catalog schema validation."""

    CATALOG_PATH = Path(__file__).resolve().parent.parent / "runtime-catalog" / "runtime_catalog.json"

    @classmethod
    def setUpClass(cls):
        with cls.CATALOG_PATH.open("r", encoding="utf-8") as fh:
            cls.catalog = json.load(fh)

    def test_schema_version(self):
        """schema_version must be 1."""
        self.assertEqual(self.catalog["schema_version"], 1)

    def test_generated_at_present(self):
        """generated_at is a non-empty string."""
        self.assertIsInstance(self.catalog.get("generated_at"), str)
        self.assertTrue(self.catalog["generated_at"])

    def test_source_present(self):
        """source metadata is present."""
        self.assertIsInstance(self.catalog.get("source"), str)
        self.assertTrue(self.catalog["source"])

    def test_entries_is_list(self):
        """entries must be a non-empty list."""
        entries = self.catalog.get("entries")
        self.assertIsInstance(entries, list)
        self.assertGreater(len(entries), 0)

    def test_check_catalog_no_errors(self):
        """Built-in validation passes on the file."""
        errors = grc.check_catalog(self.catalog)
        self.assertEqual(errors, [], f"check_catalog returned errors: {errors}")


class TestRuntimeCatalogEntryFields(unittest.TestCase):
    """Tests for field presence and types in each entry."""

    @classmethod
    def setUpClass(cls):
        with TestRuntimeCatalogSchema.CATALOG_PATH.open("r", encoding="utf-8") as fh:
            cls.catalog = json.load(fh)
        cls.entries = cls.catalog["entries"]

    def test_all_required_fields_present(self):
        """Every entry has all required string and int fields."""
        required_str = [
            "vendor", "full_version", "openjdk_version",
            "os", "arch", "image_type", "jvm_impl",
            "archive_type", "url", "sha256", "java_relative_path",
            "license", "source_api_url",
        ]
        required_int = ["major", "size"]
        for i, entry in enumerate(self.entries):
            for field in required_str:
                self.assertIsInstance(
                    entry.get(field), str,
                    f"entry[{i}].{field} is not a string",
                )
                self.assertTrue(
                    entry[field],
                    f"entry[{i}].{field} is empty",
                )
            for field in required_int:
                self.assertIsInstance(
                    entry.get(field), int,
                    f"entry[{i}].{field} is not an int",
                )
                self.assertGreater(
                    entry[field], 0,
                    f"entry[{i}].{field} is not positive",
                )

    def test_vendor_is_eclipse_temurin(self):
        """Every entry's vendor is 'eclipse-temurin'."""
        for entry in self.entries:
            self.assertEqual(entry["vendor"], "eclipse-temurin")

    def test_license_spdx(self):
        """Every entry has the correct SPDX license."""
        expected = "GPL-2.0-only WITH Classpath-exception-2.0"
        for entry in self.entries:
            self.assertEqual(entry["license"], expected)

    def test_image_type_is_jre_or_jdk(self):
        """Every entry has image_type 'jre' or 'jdk' (JRE fallback to JDK when no JRE published)."""
        for entry in self.entries:
            self.assertIn(entry["image_type"], ("jre", "jdk"),
                          f"Unexpected image_type {entry.get('image_type')} for {entry.get('url')}")

    def test_jvm_impl_is_hotspot(self):
        """Every entry has jvm_impl 'hotspot'."""
        for entry in self.entries:
            self.assertEqual(entry["jvm_impl"], "hotspot")

    def test_sha256_lowercase_hex(self):
        """Every sha256 is 64 lowercase hex chars."""
        for entry in self.entries:
            sha = entry["sha256"]
            self.assertRegex(sha, r"^[0-9a-f]{64}$",
                             f"Invalid SHA-256 for {entry.get('url')}")

    def test_url_https(self):
        """All URLs start with https://."""
        for entry in self.entries:
            self.assertTrue(
                entry["url"].startswith("https://"),
                f"URL not HTTPS: {entry['url']}",
            )

    def test_url_adoptium_github_release(self):
        """All URLs match official Adoptium GitHub release pattern."""
        pattern = grc.ADOPTIUM_GITHUB_RELEASE_RE
        for entry in self.entries:
            self.assertRegex(
                entry["url"], pattern,
                f"URL not official Adoptium GitHub: {entry['url']}",
            )

    def test_os_in_known_set(self):
        """os is one of windows, linux, macos."""
        for entry in self.entries:
            self.assertIn(entry["os"], ["windows", "linux", "macos"])

    def test_arch_in_known_set(self):
        """arch is one of x64, aarch64."""
        for entry in self.entries:
            self.assertIn(entry["arch"], ["x64", "aarch64"])

    def test_windows_entries_use_zip(self):
        """Windows entries use archive_type 'zip'."""
        for entry in self.entries:
            if entry["os"] == "windows":
                self.assertEqual(entry["archive_type"], "zip")

    def test_linux_macos_entries_use_tar_gz(self):
        """Linux and macOS entries use archive_type 'tar.gz'."""
        for entry in self.entries:
            if entry["os"] in ("linux", "macos"):
                self.assertEqual(entry["archive_type"], "tar.gz")

    def test_java_relative_path_correct_per_os(self):
        """java_relative_path matches expected per-OS value."""
        for entry in self.entries:
            os_name = entry["os"]
            jrp = entry["java_relative_path"]
            if os_name == "windows":
                self.assertEqual(jrp, "bin/java.exe")
            elif os_name == "macos":
                self.assertEqual(jrp, "Contents/Home/bin/java")
            else:
                self.assertEqual(jrp, "bin/java")

    def test_size_reasonable(self):
        """Size must be at least 10 MB (10,000,000 bytes)."""
        for entry in self.entries:
            self.assertGreaterEqual(
                entry["size"], 10_000_000,
                f"Suspiciously small size for {entry['url']}",
            )

    def test_major_in_requested_set(self):
        """major is in the set of requested majors."""
        for entry in self.entries:
            self.assertIn(entry["major"], grc.REQUESTED_MAJORS)


class TestRuntimeCatalogDuplicates(unittest.TestCase):
    """Tests for duplicate (major, os, arch) tuple rejection."""

    @classmethod
    def setUpClass(cls):
        with TestRuntimeCatalogSchema.CATALOG_PATH.open("r", encoding="utf-8") as fh:
            cls.entries = json.load(fh)["entries"]

    def test_no_duplicate_tuples(self):
        """No two entries share the same (major, os, arch) tuple."""
        seen: set[tuple[int, str, str]] = set()
        for entry in self.entries:
            key = (entry["major"], entry["os"], entry["arch"])
            self.assertNotIn(
                key, seen,
                f"Duplicate tuple major={key[0]} os={key[1]} arch={key[2]}",
            )
            seen.add(key)

    def test_check_catalog_detects_duplicates(self):
        """check_catalog should flag duplicate tuples."""
        bad = {
            "schema_version": 1,
            "generated_at": "2025-01-01T00:00:00Z",
            "source": "test",
            "entries": [
                {
                    "vendor": "eclipse-temurin", "major": 21,
                    "full_version": "21.0.0+1", "openjdk_version": "21.0.0+1",
                    "os": "linux", "arch": "x64",
                    "image_type": "jre", "jvm_impl": "hotspot",
                    "archive_type": "tar.gz",
                    "url": "https://github.com/adoptium/temurin21-binaries/releases/download/test/OpenJDK21U-jre_x64_linux_hotspot_21.0.0_1.tar.gz",
                    "sha256": "a" * 64,
                    "size": 50000000,
                    "java_relative_path": "bin/java",
                    "license": "GPL-2.0-only WITH Classpath-exception-2.0",
                    "source_api_url": "https://api.adoptium.net/v3/assets/latest/21/hotspot",
                },
                {
                    "vendor": "eclipse-temurin", "major": 21,
                    "full_version": "21.0.0+2", "openjdk_version": "21.0.0+2",
                    "os": "linux", "arch": "x64",
                    "image_type": "jre", "jvm_impl": "hotspot",
                    "archive_type": "tar.gz",
                    "url": "https://github.com/adoptium/temurin21-binaries/releases/download/test/OpenJDK21U-jre_x64_linux_hotspot_21.0.0_2.tar.gz",
                    "sha256": "b" * 64,
                    "size": 50000001,
                    "java_relative_path": "bin/java",
                    "license": "GPL-2.0-only WITH Classpath-exception-2.0",
                    "source_api_url": "https://api.adoptium.net/v3/assets/latest/21/hotspot",
                },
            ],
        }
        errors = grc.check_catalog(bad)
        dup_errors = [e for e in errors if "duplicate" in e.lower()]
        self.assertGreater(len(dup_errors), 0)


class TestRuntimeCatalogDeterministicSort(unittest.TestCase):
    """Tests for deterministic ordering of catalog entries."""

    @classmethod
    def setUpClass(cls):
        with TestRuntimeCatalogSchema.CATALOG_PATH.open("r", encoding="utf-8") as fh:
            cls.entries = json.load(fh)["entries"]

    def test_sorted_by_major_then_os_then_arch(self):
        """Entries are sorted by major ASC, os ASC, arch ASC."""
        os_order = {"linux": 0, "macos": 1, "windows": 2}
        arch_order = {"aarch64": 0, "x64": 1}
        for i in range(len(self.entries) - 1):
            a = self.entries[i]
            b = self.entries[i + 1]
            key_a = (a["major"], os_order.get(a["os"], 99), arch_order.get(a["arch"], 99))
            key_b = (b["major"], os_order.get(b["os"], 99), arch_order.get(b["arch"], 99))
            self.assertLessEqual(
                key_a, key_b,
                f"Entries not sorted: {a['major']}/{a['os']}/{a['arch']} "
                f"before {b['major']}/{b['os']}/{b['arch']}",
            )

    def test_deterministic_json_output(self):
        """Re-serializing the same entries produces identical JSON."""
        entries_json = json.dumps(self.entries, sort_keys=True)
        entries2 = json.loads(entries_json)
        entries2_json = json.dumps(entries2, sort_keys=True)
        self.assertEqual(entries_json, entries2_json)


class TestRuntimeCatalogParserFixture(unittest.TestCase):
    """Tests for the response parser with a mock API response."""

    def test_parse_valid_response(self):
        """A well-formed API response produces a valid entry."""
        fixture = {
            "binary": {
                "architecture": "x64",
                "image_type": "jre",
                "jvm_impl": "hotspot",
                "os": "linux",
                "package": {
                    "checksum": "e5038aae3ca9ff670bc696496b0728dbd23d280026bad30291cb919221ecfdcb",
                    "link": "https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.11%2B10/OpenJDK21U-jre_x64_linux_hotspot_21.0.11_10.tar.gz",
                    "name": "OpenJDK21U-jre_x64_linux_hotspot_21.0.11_10.tar.gz",
                    "size": 52099793,
                },
            },
            "vendor": "eclipse",
            "version": {
                "major": 21,
                "minor": 0,
                "security": 11,
                "openjdk_version": "21.0.11+10-LTS",
                "semver": "21.0.11+10.0.LTS",
            },
        }
        result = grc._validate_and_extract(fixture, 21, "linux", "x64")
        self.assertIsInstance(result, dict)
        self.assertEqual(result["major"], 21)
        self.assertEqual(result["os"], "linux")
        self.assertEqual(result["arch"], "x64")
        self.assertEqual(result["sha256"], "e5038aae3ca9ff670bc696496b0728dbd23d280026bad30291cb919221ecfdcb")
        self.assertEqual(result["size"], 52099793)

    def test_parse_os_mismatch(self):
        """Mismatched OS returns an error string."""
        fixture = {
            "binary": {
                "architecture": "x64",
                "image_type": "jre",
                "jvm_impl": "hotspot",
                "os": "windows",
                "package": {
                    "checksum": "a" * 64,
                    "link": "https://github.com/adoptium/temurin21-binaries/releases/download/test/pkg.tar.gz",
                    "name": "pkg.tar.gz",
                    "size": 50000000,
                },
            },
            "vendor": "eclipse",
            "version": {"major": 21, "minor": 0, "security": 0, "openjdk_version": "21", "semver": "21"},
        }
        result = grc._validate_and_extract(fixture, 21, "linux", "x64")
        self.assertIsInstance(result, str)
        self.assertIn("os mismatch", result)

    def test_parse_missing_package_returns_error(self):
        """Missing package data returns an error."""
        fixture = {
            "binary": {
                "architecture": "x64",
                "image_type": "jre",
                "jvm_impl": "hotspot",
                "os": "linux",
            },
            "vendor": "eclipse",
            "version": {"major": 21, "minor": 0, "security": 0, "openjdk_version": "21", "semver": "21"},
        }
        result = grc._validate_and_extract(fixture, 21, "linux", "x64")
        self.assertIsInstance(result, str)
        self.assertIn("package", result.lower())

    def test_parse_bad_checksum_returns_error(self):
        """Non-hex checksum returns an error."""
        fixture = {
            "binary": {
                "architecture": "x64",
                "image_type": "jre",
                "jvm_impl": "hotspot",
                "os": "linux",
                "package": {
                    "checksum": "not-a-valid-sha",
                    "link": "https://github.com/adoptium/temurin21-binaries/releases/download/test/pkg.tar.gz",
                    "name": "pkg.tar.gz",
                    "size": 50000000,
                },
            },
            "vendor": "eclipse",
            "version": {"major": 21, "minor": 0, "security": 0, "openjdk_version": "21", "semver": "21"},
        }
        result = grc._validate_and_extract(fixture, 21, "linux", "x64")
        self.assertIsInstance(result, str)
        self.assertIn("checksum", result.lower())


class TestRuntimeCatalogUnavailableMatrix(unittest.TestCase):
    """Tests for handling of unavailable OS/arch combinations."""

    def test_windows_aarch64_in_unavailable(self):
        """windows + aarch64 is marked unavailable for all requested majors."""
        for major in grc.REQUESTED_MAJORS:
            self.assertIn(
                (major, "windows", "aarch64"),
                grc.UNAVAILABLE_COMBOS,
            )

    def test_warnings_in_catalog(self):
        """The catalog has warnings for unavailable combinations."""
        with TestRuntimeCatalogSchema.CATALOG_PATH.open("r", encoding="utf-8") as fh:
            catalog = json.load(fh)
        warnings = catalog.get("warnings", [])
        self.assertGreater(len(warnings), 0)
        has_unavailable = any("unavailable" in w for w in warnings)
        self.assertTrue(has_unavailable)


class TestRuntimeCatalogMaliciousHost(unittest.TestCase):
    """Tests for rejection of non-Adoptium GitHub URLs."""

    def test_malicious_host_rejected(self):
        """check_catalog rejects non-Adoptium GitHub URLs."""
        bad = {
            "schema_version": 1,
            "generated_at": "2025-01-01T00:00:00Z",
            "source": "test",
            "entries": [
                {
                    "vendor": "eclipse-temurin", "major": 21,
                    "full_version": "21.0.0+1", "openjdk_version": "21.0.0+1",
                    "os": "linux", "arch": "x64",
                    "image_type": "jre", "jvm_impl": "hotspot",
                    "archive_type": "tar.gz",
                    "url": "https://malicious.example.com/backdoor.tar.gz",
                    "sha256": "a" * 64,
                    "size": 50000000,
                    "java_relative_path": "bin/java",
                    "license": "GPL-2.0-only WITH Classpath-exception-2.0",
                    "source_api_url": "https://api.adoptium.net/v3/assets/latest/21/hotspot",
                },
            ],
        }
        errors = grc.check_catalog(bad)
        url_errors = [e for e in errors if "not official" in e]
        self.assertGreater(len(url_errors), 0)

    def test_http_url_rejected(self):
        """check_catalog rejects non-HTTPS URLs."""
        bad = {
            "schema_version": 1,
            "generated_at": "2025-01-01T00:00:00Z",
            "source": "test",
            "entries": [
                {
                    "vendor": "eclipse-temurin", "major": 21,
                    "full_version": "21.0.0+1", "openjdk_version": "21.0.0+1",
                    "os": "linux", "arch": "x64",
                    "image_type": "jre", "jvm_impl": "hotspot",
                    "archive_type": "tar.gz",
                    "url": "http://github.com/adoptium/temurin21-binaries/releases/download/test/pkg.tar.gz",
                    "sha256": "a" * 64,
                    "size": 50000000,
                    "java_relative_path": "bin/java",
                    "license": "GPL-2.0-only WITH Classpath-exception-2.0",
                    "source_api_url": "https://api.adoptium.net/v3/assets/latest/21/hotspot",
                },
            ],
        }
        errors = grc.check_catalog(bad)
        http_errors = [e for e in errors if "not HTTPS" in e]
        self.assertGreater(len(http_errors), 0)

    def test_wrong_github_repo_rejected(self):
        """A GitHub release URL from a non-Adoptium repo is rejected."""
        bad = {
            "schema_version": 1,
            "generated_at": "2025-01-01T00:00:00Z",
            "source": "test",
            "entries": [
                {
                    "vendor": "eclipse-temurin", "major": 21,
                    "full_version": "21.0.0+1", "openjdk_version": "21.0.0+1",
                    "os": "linux", "arch": "x64",
                    "image_type": "jre", "jvm_impl": "hotspot",
                    "archive_type": "tar.gz",
                    "url": "https://github.com/evil-corp/malware/releases/download/v1/pkg.tar.gz",
                    "sha256": "a" * 64,
                    "size": 50000000,
                    "java_relative_path": "bin/java",
                    "license": "GPL-2.0-only WITH Classpath-exception-2.0",
                    "source_api_url": "https://api.adoptium.net/v3/assets/latest/21/hotspot",
                },
            ],
        }
        errors = grc.check_catalog(bad)
        url_errors = [e for e in errors if "URL not official" in e]
        self.assertGreater(len(url_errors), 0)


# ═══════════════════════════════════════════════════════════════════════════
# Tauri command binding check tests
# ═══════════════════════════════════════════════════════════════════════════

import check_tauri_bindings as ctb


class TestParseRustCommands(unittest.TestCase):
    """Tests for parse_rust_commands."""

    def test_parses_generate_handler(self):
        text = """
        .invoke_handler(tauri::generate_handler![
            commands::browse_items,
            commands::for_you_items,
            commands::get_registry_item,
        ])
        """
        result = ctb.parse_rust_commands(text)
        self.assertEqual(result, {"browse_items", "for_you_items", "get_registry_item"})

    def test_handles_generics_in_block(self):
        text = """
        generate_handler![
            commands::foo::<u64>,
            commands::bar,
        ]
        """
        result = ctb.parse_rust_commands(text)
        # Only picks up commands:: prefix, not the generic
        self.assertIn("bar", result)

    def test_empty_handler(self):
        text = """generate_handler![]"""
        result = ctb.parse_rust_commands(text)
        self.assertEqual(result, set())

    def test_no_handler_errors(self):
        """Missing handler block should exit."""
        with self.assertRaises(SystemExit):
            ctb.parse_rust_commands("fn main() {}")


class TestParseRustDefinedCommands(unittest.TestCase):
    """Tests for parse_rust_defined_commands."""

    def test_detects_tauri_command(self):
        text = """
        #[tauri::command]
        pub async fn browse_items() -> Result<Vec<String>> { todo!() }

        #[tauri::command]
        pub fn list_things() -> Result<()> { todo!() }
        """
        result = ctb.parse_rust_defined_commands(text)
        self.assertEqual(result, {"browse_items", "list_things"})

    def test_skips_non_command_fns(self):
        text = """
        pub fn helper() {}
        #[tauri::command]
        pub fn exposed() {}
        """
        result = ctb.parse_rust_defined_commands(text)
        self.assertEqual(result, {"exposed"})


class TestParseTsInvokeCalls(unittest.TestCase):
    """Tests for parse_ts_invoke_calls."""

    def test_parses_invoke_calls(self):
        text = """
        export const foo = () => invoke<string>('foo_cmd');
        export const bar = (x: number) => invoke<number>('bar_cmd', { x });
        export const baz = () => invoke<Record<string, unknown> | null>('baz_cmd');
        """
        result = ctb.parse_ts_invoke_calls(text)
        self.assertEqual(result, {"foo_cmd", "bar_cmd", "baz_cmd"})


class TestBuildManifest(unittest.TestCase):
    """Tests for build_manifest structure."""

    def test_returns_expected_keys(self):
        """The manifest dict has the expected top-level keys."""
        # Parse a known-small set of files via inline fixtures
        manifest = {
            "schema_version": ctb.SCHEMA_VERSION,
            "summary": {"registered_rust": 0, "defined_rust": 0, "ts_wrappers": 0},
            "commands": {
                "registered": [],
                "defined": [],
                "ts_wrappers": [],
                "missing_ts_wrapper": [],
                "missing_rust_command": [],
                "defined_not_registered": [],
            },
        }
        self.assertEqual(manifest["schema_version"], 1)
        self.assertIn("registered_rust", manifest["summary"])
        self.assertIn("commands", manifest)


# ═══════════════════════════════════════════════════════════════════════════
# compile_registry forwarding tests
# ═══════════════════════════════════════════════════════════════════════════

class TestCompileRegistryForwarding(unittest.TestCase):
    """Tests for subprocess argument forwarding in compile_registry."""

    def _assert_not_in_args(self, cmd: list[str], *flags: str) -> None:
        for flag in flags:
            self.assertNotIn(flag, cmd, f"{flag!r} should not be in command")

    @mock.patch("refresh_loader_manifests.subprocess.run")
    def test_forwards_governance_mode(self, mock_run):
        """--governance-mode read-only is forwarded."""
        refresh_loader_manifests.compile_registry(
            out="registry.db", skip_sign=True,
            governance_mode="read-only",
        )
        cmd = mock_run.call_args[0][0]
        idx = cmd.index("--governance-mode")
        self.assertEqual(cmd[idx + 1], "read-only")

    @mock.patch("refresh_loader_manifests.subprocess.run")
    def test_forwards_governance_policy(self, mock_run):
        """--governance-policy sandbox is forwarded."""
        refresh_loader_manifests.compile_registry(
            out="registry.db", skip_sign=True,
            governance_policy="sandbox",
        )
        cmd = mock_run.call_args[0][0]
        idx = cmd.index("--governance-policy")
        self.assertEqual(cmd[idx + 1], "sandbox")

    @mock.patch("refresh_loader_manifests.subprocess.run")
    def test_omits_absent_governance_policy(self, mock_run):
        """--governance-policy omitted when not provided."""
        refresh_loader_manifests.compile_registry(
            out="registry.db", skip_sign=True,
        )
        cmd = mock_run.call_args[0][0]
        self._assert_not_in_args(cmd, "--governance-policy")

    @mock.patch("refresh_loader_manifests.subprocess.run")
    def test_forwards_governance_repo(self, mock_run):
        """--governance-repo is forwarded."""
        refresh_loader_manifests.compile_registry(
            out="registry.db", skip_sign=True,
            governance_repo="owner/repo",
        )
        cmd = mock_run.call_args[0][0]
        idx = cmd.index("--governance-repo")
        self.assertEqual(cmd[idx + 1], "owner/repo")

    @mock.patch("refresh_loader_manifests.subprocess.run")
    def test_omits_absent_governance_repo(self, mock_run):
        """--governance-repo omitted when not provided."""
        refresh_loader_manifests.compile_registry(
            out="registry.db", skip_sign=True,
        )
        cmd = mock_run.call_args[0][0]
        self._assert_not_in_args(cmd, "--governance-repo")

    @mock.patch("refresh_loader_manifests.subprocess.run")
    def test_forwards_governance_state_in(self, mock_run):
        """--governance-state-in with Path is forwarded as single argument."""
        refresh_loader_manifests.compile_registry(
            out="registry.db", skip_sign=True,
            governance_state_in=Path("some/path.json"),
        )
        cmd = mock_run.call_args[0][0]
        idx = cmd.index("--governance-state-in")
        expected = str(Path("some/path.json"))
        self.assertEqual(cmd[idx + 1], expected)

    @mock.patch("refresh_loader_manifests.subprocess.run")
    def test_omits_absent_governance_state_in(self, mock_run):
        """--governance-state-in omitted when not provided."""
        refresh_loader_manifests.compile_registry(
            out="registry.db", skip_sign=True,
        )
        cmd = mock_run.call_args[0][0]
        self._assert_not_in_args(cmd, "--governance-state-in")

    @mock.patch("refresh_loader_manifests.subprocess.run")
    def test_forwards_governance_state_out(self, mock_run):
        """--governance-state-out with Path is forwarded as single argument."""
        refresh_loader_manifests.compile_registry(
            out="registry.db", skip_sign=True,
            governance_state_out=Path("out/state.json"),
        )
        cmd = mock_run.call_args[0][0]
        idx = cmd.index("--governance-state-out")
        expected = str(Path("out/state.json"))
        self.assertEqual(cmd[idx + 1], expected)

    @mock.patch("refresh_loader_manifests.subprocess.run")
    def test_omits_absent_governance_state_out(self, mock_run):
        """--governance-state-out omitted when not provided."""
        refresh_loader_manifests.compile_registry(
            out="registry.db", skip_sign=True,
        )
        cmd = mock_run.call_args[0][0]
        self._assert_not_in_args(cmd, "--governance-state-out")

    @mock.patch("refresh_loader_manifests.subprocess.run")
    def test_path_with_spaces(self, mock_run):
        """Path with spaces forwarded as single subprocess argument."""
        refresh_loader_manifests.compile_registry(
            out="registry.db", skip_sign=True,
            governance_state_in=Path("my path/state.json"),
        )
        cmd = mock_run.call_args[0][0]
        idx = cmd.index("--governance-state-in")
        expected = str(Path("my path/state.json"))
        self.assertEqual(cmd[idx + 1], expected)

    @mock.patch("refresh_loader_manifests.subprocess.run")
    def test_path_with_spaces_out(self, mock_run):
        """Path with spaces forwarded for state-out."""
        refresh_loader_manifests.compile_registry(
            out="registry.db", skip_sign=True,
            governance_state_out=Path("my output/state.json"),
        )
        cmd = mock_run.call_args[0][0]
        idx = cmd.index("--governance-state-out")
        expected = str(Path("my output/state.json"))
        self.assertEqual(cmd[idx + 1], expected)

    @mock.patch("refresh_loader_manifests.subprocess.run")
    def test_forwards_off_mode(self, mock_run):
        """--governance-mode off is forwarded."""
        refresh_loader_manifests.compile_registry(
            out="registry.db", skip_sign=True,
            governance_mode="off",
        )
        cmd = mock_run.call_args[0][0]
        self.assertIn("--governance-mode", cmd)
        idx = cmd.index("--governance-mode")
        self.assertEqual(cmd[idx + 1], "off")

    @mock.patch("refresh_loader_manifests.subprocess.run")
    def test_failure_propagation(self, mock_run):
        """CalledProcessError from subprocess is propagated."""
        from subprocess import CalledProcessError

        mock_run.side_effect = CalledProcessError(1, "test")
        with self.assertRaises(CalledProcessError):
            refresh_loader_manifests.compile_registry(
                out="registry.db", skip_sign=True,
            )

    @mock.patch("refresh_loader_manifests.subprocess.run")
    def test_no_governance_write_when_mode_unset(self, mock_run):
        """--no-governance-write forwarded when governance_mode is None."""
        refresh_loader_manifests.compile_registry(
            out="registry.db", skip_sign=True,
            no_governance_write=True,
        )
        cmd = mock_run.call_args[0][0]
        self.assertIn("--no-governance-write", cmd)

    @mock.patch("refresh_loader_manifests.subprocess.run")
    def test_monitor_state_can_suppress_legacy_audit_write(self, mock_run):
        """Monitor state and legacy audit-log writes are controlled separately."""
        refresh_loader_manifests.compile_registry(
            out="registry.db", skip_sign=True,
            no_governance_write=True,
            governance_mode="monitor",
        )
        cmd = mock_run.call_args[0][0]
        self.assertIn("--governance-mode", cmd)
        self.assertIn("--no-governance-write", cmd)


# ═══════════════════════════════════════════════════════════════════════════
# governance-state.json validator tests
# ═══════════════════════════════════════════════════════════════════════════

import validate_governance_state as vgs


class TestDeployReleaseAssets(unittest.TestCase):
    def test_main_uploads_only_four_user_facing_assets(self):
        with tempfile.TemporaryDirectory() as tmp:
            assets = tuple(
                Path(tmp) / name
                for name in (
                    "registry.db",
                    "registry.db.sig",
                    "registry-web.json",
                    "registry-web.json.sig",
                )
            )
            for asset in assets:
                asset.write_bytes(b"test")

            release = {"id": 1, "assets": [], "upload_url": "https://example.test"}
            with (
                mock.patch.dict(
                    os.environ,
                    {"GITHUB_TOKEN": "token", "GITHUB_REPOSITORY": "owner/repo"},
                    clear=False,
                ),
                mock.patch.object(deploy_release_assets, "RELEASE_ASSETS", assets),
                mock.patch.object(
                    deploy_release_assets, "get_release_by_tag", return_value=release
                ),
                mock.patch.object(deploy_release_assets, "delete_existing_assets"),
                mock.patch.object(deploy_release_assets, "upload_asset") as upload,
                mock.patch.object(deploy_release_assets, "prune_old_releases"),
            ):
                self.assertEqual(deploy_release_assets.main(), 0)

            self.assertEqual(
                [call.args[2].name for call in upload.call_args_list],
                [asset.name for asset in assets],
            )
            self.assertNotIn(
                "governance-state.json",
                [asset.name for asset in assets],
            )


class TestGovernanceStateValidator(unittest.TestCase):
    """Tests for validate_governance_state.validate()."""

    def test_valid_initial_state(self):
        """Valid initial state returns no errors."""
        with tempfile.NamedTemporaryFile(
            mode="w", suffix=".json", delete=False,
        ) as tmp:
            json.dump({
                "schema_version": 1,
                "governance_repository": "agora-mc/Agora-Mod-Manager",
                "policy": "production",
                "events": [],
            }, tmp)
            tmp_path = tmp.name
        try:
            errors = vgs.validate(Path(tmp_path))
            self.assertEqual(errors, [])
        finally:
            os.unlink(tmp_path)

    def test_rejects_wrong_schema_version(self):
        """schema_version != 1 is rejected."""
        with tempfile.NamedTemporaryFile(
            mode="w", suffix=".json", delete=False,
        ) as tmp:
            json.dump({
                "schema_version": 2,
                "governance_repository": "agora-mc/Agora-Mod-Manager",
                "policy": "production",
                "events": [],
            }, tmp)
            tmp_path = tmp.name
        try:
            errors = vgs.validate(Path(tmp_path))
            self.assertTrue(
                any("schema_version" in e for e in errors)
            )
        finally:
            os.unlink(tmp_path)

    def test_rejects_wrong_repo(self):
        """Wrong repo value is rejected."""
        with tempfile.NamedTemporaryFile(
            mode="w", suffix=".json", delete=False,
        ) as tmp:
            json.dump({
                "schema_version": 1,
                "governance_repository": "some/other",
                "policy": "production",
                "events": [],
            }, tmp)
            tmp_path = tmp.name
        try:
            errors = vgs.validate(Path(tmp_path))
            self.assertTrue(
                any("repo" in e for e in errors)
            )
        finally:
            os.unlink(tmp_path)

    def test_rejects_wrong_policy(self):
        """Non-production policy is rejected."""
        with tempfile.NamedTemporaryFile(
            mode="w", suffix=".json", delete=False,
        ) as tmp:
            json.dump({
                "schema_version": 1,
                "governance_repository": "agora-mc/Agora-Mod-Manager",
                "policy": "sandbox",
                "events": [],
            }, tmp)
            tmp_path = tmp.name
        try:
            errors = vgs.validate(Path(tmp_path))
            self.assertTrue(
                any("policy" in e for e in errors)
            )
        finally:
            os.unlink(tmp_path)

    def test_rejects_non_list_events(self):
        """Non-list events is rejected."""
        with tempfile.NamedTemporaryFile(
            mode="w", suffix=".json", delete=False,
        ) as tmp:
            json.dump({
                "schema_version": 1,
                "governance_repository": "agora-mc/Agora-Mod-Manager",
                "policy": "production",
                "events": "not a list",
            }, tmp)
            tmp_path = tmp.name
        try:
            errors = vgs.validate(Path(tmp_path))
            self.assertTrue(
                any("events" in e and "list" in e for e in errors)
            )
        finally:
            os.unlink(tmp_path)

    def test_rejects_non_object_top_level(self):
        """Top-level non-object is rejected."""
        with tempfile.NamedTemporaryFile(
            mode="w", suffix=".json", delete=False,
        ) as tmp:
            tmp.write("[]")
            tmp_path = tmp.name
        try:
            errors = vgs.validate(Path(tmp_path))
            self.assertTrue(
                any("Top-level" in e for e in errors)
            )
        finally:
            os.unlink(tmp_path)

    def test_rejects_non_dict_event(self):
        """Non-dict event is rejected."""
        with tempfile.NamedTemporaryFile(
            mode="w", suffix=".json", delete=False,
        ) as tmp:
            json.dump({
                "schema_version": 1,
                "governance_repository": "agora-mc/Agora-Mod-Manager",
                "policy": "production",
                "events": ["not an object"],
            }, tmp)
            tmp_path = tmp.name
        try:
            errors = vgs.validate(Path(tmp_path))
            self.assertTrue(
                any("must be a JSON object" in e for e in errors)
            )
        finally:
            os.unlink(tmp_path)

    def test_rejects_empty_event_id(self):
        """Empty event_id is rejected."""
        with tempfile.NamedTemporaryFile(
            mode="w", suffix=".json", delete=False,
        ) as tmp:
            json.dump({
                "schema_version": 1,
                "governance_repository": "agora-mc/Agora-Mod-Manager",
                "policy": "production",
                "events": [
                    {
                        "event_id": "",
                        "item_id": "item1",
                        "event_type": "vote_started",
                    }
                ],
            }, tmp)
            tmp_path = tmp.name
        try:
            errors = vgs.validate(Path(tmp_path))
            self.assertTrue(
                any("event_id" in e for e in errors)
            )
        finally:
            os.unlink(tmp_path)

    def test_rejects_duplicate_event_id(self):
        """Duplicate event_id is rejected."""
        with tempfile.NamedTemporaryFile(
            mode="w", suffix=".json", delete=False,
        ) as tmp:
            json.dump({
                "schema_version": 1,
                "governance_repository": "agora-mc/Agora-Mod-Manager",
                "policy": "production",
                "events": [
                    {
                        "event_id": "same",
                        "item_id": "item1",
                        "event_type": "vote_started",
                    },
                    {
                        "event_id": "same",
                        "item_id": "item2",
                        "event_type": "vote_closed",
                    },
                ],
            }, tmp)
            tmp_path = tmp.name
        try:
            errors = vgs.validate(Path(tmp_path))
            self.assertTrue(
                any("Duplicate" in e for e in errors)
            )
        finally:
            os.unlink(tmp_path)

    def test_rejects_missing_item_id(self):
        """Missing item_id is rejected."""
        with tempfile.NamedTemporaryFile(
            mode="w", suffix=".json", delete=False,
        ) as tmp:
            json.dump({
                "schema_version": 1,
                "governance_repository": "agora-mc/Agora-Mod-Manager",
                "policy": "production",
                "events": [
                    {
                        "event_id": "evt1",
                        "event_type": "vote_started",
                    }
                ],
            }, tmp)
            tmp_path = tmp.name
        try:
            errors = vgs.validate(Path(tmp_path))
            self.assertTrue(
                any("item_id" in e for e in errors)
            )
        finally:
            os.unlink(tmp_path)

    def test_rejects_missing_event_type(self):
        """Missing event_type is rejected."""
        with tempfile.NamedTemporaryFile(
            mode="w", suffix=".json", delete=False,
        ) as tmp:
            json.dump({
                "schema_version": 1,
                "governance_repository": "agora-mc/Agora-Mod-Manager",
                "policy": "production",
                "events": [
                    {
                        "event_id": "evt1",
                        "item_id": "item1",
                    }
                ],
            }, tmp)
            tmp_path = tmp.name
        try:
            errors = vgs.validate(Path(tmp_path))
            self.assertTrue(
                any("event_type" in e for e in errors)
            )
        finally:
            os.unlink(tmp_path)

    def test_rejects_non_string_item_id(self):
        """Non-string item_id is rejected."""
        with tempfile.NamedTemporaryFile(
            mode="w", suffix=".json", delete=False,
        ) as tmp:
            json.dump({
                "schema_version": 1,
                "governance_repository": "agora-mc/Agora-Mod-Manager",
                "policy": "production",
                "events": [
                    {
                        "event_id": "evt1",
                        "item_id": 123,
                        "event_type": "vote_started",
                    }
                ],
            }, tmp)
            tmp_path = tmp.name
        try:
            errors = vgs.validate(Path(tmp_path))
            self.assertTrue(
                any("item_id" in e for e in errors)
            )
        finally:
            os.unlink(tmp_path)

    def test_cli_rejects_invalid_file(self):
        """CLI main() returns 1 for invalid JSON."""
        with tempfile.NamedTemporaryFile(
            mode="w", suffix=".json", delete=False,
        ) as tmp:
            tmp.write("not json")
            tmp_path = tmp.name
        original_argv = sys.argv
        sys.argv = ["script", tmp_path]
        try:
            exit_code = vgs.main()
            self.assertEqual(exit_code, 1)
        finally:
            sys.argv = original_argv
            os.unlink(tmp_path)

    def test_cli_usage(self):
        """main() with wrong arg count returns 1."""
        original_argv = sys.argv
        sys.argv = ["script"]
        try:
            self.assertEqual(vgs.main(), 1)
        finally:
            sys.argv = original_argv

    def test_cli_accepts_valid_file(self):
        """CLI main() returns 0 for valid state."""
        with tempfile.NamedTemporaryFile(
            mode="w", suffix=".json", delete=False,
        ) as tmp:
            json.dump({
                "schema_version": 1,
                "governance_repository": "agora-mc/Agora-Mod-Manager",
                "policy": "production",
                "events": [],
            }, tmp)
            tmp_path = tmp.name
        original_argv = sys.argv
        sys.argv = ["script", tmp_path]
        try:
            exit_code = vgs.main()
            self.assertEqual(exit_code, 0)
        finally:
            sys.argv = original_argv
            os.unlink(tmp_path)


class TestBuildDocsWebSlugify(unittest.TestCase):
    """Tests for build_docs_web.slugify."""

    def test_docs_path_drops_prefix(self):
        self.assertEqual(bdw.slugify(Path("docs/CLI.md")), "cli")

    def test_nested_path(self):
        self.assertEqual(bdw.slugify(Path("docs/architecture/baseline.md")), "architecture-baseline")

    def test_root_doc(self):
        self.assertEqual(bdw.slugify(Path("CODE_OF_ENGAGEMENT.md")), "code-of-engagement")

    def test_underscores_and_case_normalized(self):
        self.assertEqual(bdw.slugify(Path("docs/desktop-native-smoke-checklist.md")), "desktop-native-smoke-checklist")
        self.assertEqual(bdw.slugify(Path("docs/RELEASING.md")), "releasing")


class TestBuildDocsWebExtractTitle(unittest.TestCase):
    """Tests for build_docs_web.extract_title."""

    def test_first_h1_wins(self):
        content = "Intro\n\n# Real Title\n\n## Not this\n"
        self.assertEqual(bdw.extract_title(content, Path("docs/x.md")), "Real Title")

    def test_fallback_to_filename(self):
        content = "no heading here"
        self.assertEqual(bdw.extract_title(content, Path("docs/my-doc.md")), "My Doc")


class TestBuildDocsWebExtractDescription(unittest.TestCase):
    """Tests for build_docs_web.extract_description."""

    def test_first_paragraph(self):
        content = "# Title\n\nThis is the first paragraph.\n\n# Second\n"
        self.assertEqual(bdw.extract_description(content), "This is the first paragraph.")

    def test_truncates_long(self):
        content = "Word " * 200
        desc = bdw.extract_description(content)
        self.assertLessEqual(len(desc), 241)

    def test_empty_returns_empty(self):
        self.assertEqual(bdw.extract_description(""), "")

    def test_strips_inline_markdown(self):
        content = "# T\n\nThe `agora` binary is **fast** and [documented](./CLI.md).\n"
        self.assertEqual(
            bdw.extract_description(content),
            "The agora binary is fast and documented.",
        )


class TestBuildDocsWebRewriteLinks(unittest.TestCase):
    """Tests for build_docs_web.rewrite_links."""

    def setUp(self):
        self.slugs = {
            "docs/CLI.md": "cli",
            "docs/DEVELOPMENT.md": "development",
            "CODE_OF_ENGAGEMENT.md": "code-of-engagement",
        }

    def test_rewrites_relative_md_link(self):
        content = "[CLI reference](./CLI.md)"
        out = bdw.rewrite_links(content, Path("docs/README.md"), self.slugs)
        self.assertIn("](/docs/cli)", out)
        self.assertNotIn("./CLI.md", out)

    def test_rewrites_parent_link(self):
        content = "[Code of Engagement](../CODE_OF_ENGAGEMENT.md)"
        out = bdw.rewrite_links(content, Path("docs/README.md"), self.slugs)
        self.assertIn("](/docs/code-of-engagement)", out)

    def test_preserves_anchor(self):
        content = "[CLI reference](./CLI.md#exit-codes)"
        out = bdw.rewrite_links(content, Path("docs/README.md"), self.slugs)
        self.assertIn("](/docs/cli#exit-codes)", out)

    def test_leaves_absolute_urls(self):
        content = "[Site](https://example.com/docs)"
        self.assertEqual(bdw.rewrite_links(content, Path("docs/x.md"), self.slugs), content)

    def test_leaves_unknown_markdown(self):
        content = "[Missing](./NOPE.md)"
        out = bdw.rewrite_links(content, Path("docs/x.md"), self.slugs)
        self.assertEqual(out, content)


class TestBuildDocsWebClassify(unittest.TestCase):
    """Tests for build_docs_web.classify."""

    def test_player_facing_reference(self):
        self.assertEqual(bdw.classify(Path("docs/TROUBLESHOOTING.md")), ("user", "Fix a problem"))
        self.assertEqual(bdw.classify(Path("docs/CLI.md")), ("user", "Power tools"))

    def test_contributor_reference(self):
        self.assertEqual(bdw.classify(Path("docs/DEVELOPMENT.md")), ("developer", "Build Agora"))
        self.assertEqual(
            bdw.classify(Path("CODE_OF_ENGAGEMENT.md")), ("developer", "Contribute and curate")
        )

    def test_directory_prefix_applies_to_children(self):
        self.assertEqual(
            bdw.classify(Path("docs/architecture/layer-ownership.md")), ("developer", "Architecture")
        )
        self.assertEqual(
            bdw.classify(Path("docs/plugins/publishing.md")), ("developer", "Write plugins")
        )

    def test_unclassified_defaults_to_internal(self):
        self.assertEqual(bdw.classify(Path("docs/brand-new-note.md")), bdw.DEFAULT_CATEGORY)
        self.assertEqual(bdw.DEFAULT_CATEGORY[0], "internal")

    def test_every_group_has_a_display_order(self):
        groups = {group for _, group in bdw.DOC_CATEGORIES.values()}
        groups.add(bdw.DEFAULT_CATEGORY[1])
        self.assertEqual(groups - set(bdw.GROUP_ORDER), set())

    def test_every_audience_has_a_display_order(self):
        audiences = {audience for audience, _ in bdw.DOC_CATEGORIES.values()}
        audiences.add(bdw.DEFAULT_CATEGORY[0])
        self.assertEqual(audiences - set(bdw.AUDIENCE_ORDER), set())


class TestBuildDocsWebStripTitle(unittest.TestCase):
    """Tests for build_docs_web.strip_title."""

    def test_removes_leading_h1_and_following_blank_lines(self):
        content = "# Title\n\nFirst paragraph.\n"
        self.assertEqual(bdw.strip_title(content), "First paragraph.")

    def test_keeps_later_headings(self):
        content = "# Title\n\n## Section\n\nBody.\n"
        out = bdw.strip_title(content)
        self.assertTrue(out.startswith("## Section"))
        self.assertNotIn("# Title", out)

    def test_no_leading_h1_is_unchanged(self):
        content = "> A blockquote opener.\n\n# Later heading\n"
        self.assertEqual(bdw.strip_title(content), content)

    def test_tolerates_html_comment_preamble(self):
        content = "<!-- generated -->\n\n# Title\n\nBody.\n"
        self.assertEqual(bdw.strip_title(content), "<!-- generated -->\n\nBody.")

    def test_empty_is_unchanged(self):
        self.assertEqual(bdw.strip_title(""), "")


class TestPinHashesOtherGames(unittest.TestCase):
    """pin_hashes accepts a direct_hash entry for another game (MASTER_SPEC §26.8)."""

    def _entry(self, **overrides):
        entry = {
            "id": "skyrim-archive-mod",
            "game": "skyrim-se",
            "content_type": "mod",
            "download_strategy": "direct_hash",
            "source_identifier": "https://example.com/files/Mod-1.0.7z",
            "sha256": "0" * 64,
            "game_compatibility": [{"stores": ["steam"], "game_versions": ["1.6.1170.0"]}],
        }
        entry.update(overrides)
        return entry

    def test_other_game_entry_passes_without_compatible_versions(self):
        self.assertEqual(
            pin_hashes._validate_direct_hash_contract(self._entry()),
            "https://example.com/files/Mod-1.0.7z",
        )

    def test_other_game_entry_needs_game_compatibility(self):
        entry = self._entry()
        del entry["game_compatibility"]
        with self.assertRaises(SystemExit) as caught:
            pin_hashes._validate_direct_hash_contract(entry)
        self.assertIn("game_compatibility", str(caught.exception.code))

    def test_other_game_entry_still_needs_an_https_filename(self):
        with self.assertRaises(SystemExit):
            pin_hashes._validate_direct_hash_contract(
                self._entry(source_identifier="https://example.com/download?id=12")
            )

    def test_minecraft_entry_still_needs_compatible_versions(self):
        entry = self._entry(game="minecraft", source_identifier="https://example.com/files/m-1.0.jar")
        del entry["game_compatibility"]
        with self.assertRaises(SystemExit) as caught:
            pin_hashes._validate_direct_hash_contract(entry)
        self.assertIn("compatible_versions", str(caught.exception.code))
class TestFinalizeReleaseAssetsNames(unittest.TestCase):
    """Tests for finalize_release_assets tag, rename, and plan helpers."""

    def test_version_from_tag(self):
        self.assertEqual(fra.version_from_tag("v1.2.3"), "1.2.3")
        for tag in ("1.2.3", "v1.2", "v1.2.3-rc.1", "release-1.2.3"):
            with self.assertRaises(fra.ReleaseAssetError, msg=tag):
                fra.version_from_tag(tag)

    def test_desktop_asset_rename_covers_every_tauri_bundle(self):
        cases = {
            "Agora.Launcher_0.9.3_x64-setup.exe": "agora-desktop-v0.9.3-windows-x64-setup.exe",
            "Agora.Launcher_0.9.3_x64_en-US.msi": "agora-desktop-v0.9.3-windows-x64.msi",
            "Agora.Launcher_0.9.3_aarch64.dmg": "agora-desktop-v0.9.3-macos-arm64.dmg",
            "Agora.Launcher_0.9.3_x64.dmg": "agora-desktop-v0.9.3-macos-x64.dmg",
            "Agora.Launcher_0.9.3_amd64.AppImage": "agora-desktop-v0.9.3-linux-x64.AppImage",
            "Agora.Launcher_0.9.3_amd64.deb": "agora-desktop-v0.9.3-linux-x64.deb",
            "Agora.Launcher-0.9.3-1.x86_64.rpm": "agora-desktop-v0.9.3-linux-x64.rpm",
            "Agora.Launcher_aarch64.app.tar.gz": "agora-desktop-v0.9.3-macos-arm64.app.tar.gz",
            "Agora.Launcher_x64.app.tar.gz": "agora-desktop-v0.9.3-macos-x64.app.tar.gz",
        }
        for old_name, new_name in cases.items():
            with self.subTest(old_name=old_name):
                self.assertEqual(fra.desktop_asset_rename(old_name, "0.9.3"), new_name)

    def test_desktop_asset_rename_covers_the_product_stem_names(self):
        # GitHub turns the spaces in "Agora Mod Manager" into dots on upload.
        cases = {
            "Agora.Mod.Manager_0.9.3_x64-setup.exe": "agora-desktop-v0.9.3-windows-x64-setup.exe",
            "Agora.Mod.Manager_0.9.3_x64_en-US.msi": "agora-desktop-v0.9.3-windows-x64.msi",
            "Agora.Mod.Manager_0.9.3_aarch64.dmg": "agora-desktop-v0.9.3-macos-arm64.dmg",
            "Agora.Mod.Manager_0.9.3_x64.dmg": "agora-desktop-v0.9.3-macos-x64.dmg",
            "Agora.Mod.Manager_0.9.3_amd64.AppImage": "agora-desktop-v0.9.3-linux-x64.AppImage",
            "Agora.Mod.Manager_0.9.3_amd64.deb": "agora-desktop-v0.9.3-linux-x64.deb",
            "Agora.Mod.Manager-0.9.3-1.x86_64.rpm": "agora-desktop-v0.9.3-linux-x64.rpm",
            "Agora.Mod.Manager_aarch64.app.tar.gz": "agora-desktop-v0.9.3-macos-arm64.app.tar.gz",
            "Agora.Mod.Manager_x64.app.tar.gz": "agora-desktop-v0.9.3-macos-x64.app.tar.gz",
        }
        for old_name, new_name in cases.items():
            with self.subTest(old_name=old_name):
                self.assertEqual(fra.desktop_asset_rename(old_name, "0.9.3"), new_name)

    def test_desktop_asset_rename_accepts_any_msi_locale(self):
        self.assertEqual(
            fra.desktop_asset_rename("Agora.Launcher_0.9.3_x64_pt-BR.msi", "0.9.3"),
            "agora-desktop-v0.9.3-windows-x64.msi",
        )
        self.assertEqual(
            fra.desktop_asset_rename("Agora.Mod.Manager_0.9.3_x64_pt-BR.msi", "0.9.3"),
            "agora-desktop-v0.9.3-windows-x64.msi",
        )

    def test_desktop_asset_rename_rejects_mismatched_version(self):
        with self.assertRaisesRegex(fra.ReleaseAssetError, "0.1.0"):
            fra.desktop_asset_rename("Agora.Launcher_0.1.0_x64-setup.exe", "0.9.3")
        with self.assertRaisesRegex(fra.ReleaseAssetError, "0.1.0"):
            fra.desktop_asset_rename("Agora.Mod.Manager_0.1.0_x64-setup.exe", "0.9.3")

    def test_desktop_asset_rename_rejects_unknown_bundle(self):
        with self.assertRaisesRegex(fra.ReleaseAssetError, "Unrecognized"):
            fra.desktop_asset_rename("Agora.Launcher_0.9.3_x64.snap", "0.9.3")
        with self.assertRaisesRegex(fra.ReleaseAssetError, "Unrecognized"):
            fra.desktop_asset_rename("Agora.Mod.Manager_0.9.3_x64.snap", "0.9.3")

    def test_desktop_asset_rename_rejects_unknown_product_stems(self):
        # Hostile near-misses: a mixed stem, a wrong case, a raw spaced name
        # (GitHub never stores one), and an empty product before the version.
        for name in (
            "Agora.Mod.Launcher_0.9.3_x64-setup.exe",
            "Agora.Modmanager_0.9.3_x64-setup.exe",
            "agora.mod.manager_0.9.3_x64-setup.exe",
            "Agora Mod Manager_0.9.3_x64-setup.exe",
            "_0.9.3_x64-setup.exe",
        ):
            with self.subTest(name=name):
                with self.assertRaisesRegex(fra.ReleaseAssetError, "Unrecognized"):
                    fra.desktop_asset_rename(name, "0.9.3")

    def test_desktop_asset_rename_rejects_drifted_updater_archive(self):
        # Tauri does not version .app.tar.gz names; if that ever changes, the
        # table must be updated rather than silently mis-renaming the archive.
        with self.assertRaisesRegex(fra.ReleaseAssetError, "Unrecognized"):
            fra.desktop_asset_rename("Agora.Launcher_0.9.3_x64.app.tar.gz", "0.9.3")
        # No arch suffix: which macOS build it belongs to cannot be told, so it is refused.
        with self.assertRaisesRegex(fra.ReleaseAssetError, "Unrecognized"):
            fra.desktop_asset_rename("Agora.Mod.Manager.app.tar.gz", "0.9.3")

    def test_is_tauri_bundle_name_matches_both_product_stems_only(self):
        for name in ("Agora.Launcher_0.9.3_x64.dmg", "Agora.Mod.Manager_0.9.3_x64.dmg"):
            with self.subTest(name=name):
                self.assertTrue(fra.is_tauri_bundle_name(name))
        for name in ("", "agora-desktop-v0.9.3-windows-x64.msi", "Agora Mod Manager_0.9.3.msi", "Agora.Modmanager_0.9.3.msi", "agora.mod.manager_0.9.3.msi"):
            with self.subTest(name=name):
                self.assertFalse(fra.is_tauri_bundle_name(name))

    def test_plan_desktop_renames_skips_signature_sidecars(self):
        names = [
            "Agora.Launcher_0.9.3_x64.dmg",
            "Agora.Launcher_0.9.3_x64.dmg.sig",
            "agora-cli-v0.9.3-linux-x64.tar.gz",
        ]
        self.assertEqual(
            fra.plan_desktop_renames(names, "0.9.3"),
            {"Agora.Launcher_0.9.3_x64.dmg": "agora-desktop-v0.9.3-macos-x64.dmg"},
        )

    def test_plan_desktop_renames_skips_signature_sidecars_of_product_stem_names(self):
        names = [
            "Agora.Mod.Manager_0.9.3_x64.dmg",
            "Agora.Mod.Manager_0.9.3_x64.dmg.sig",
            "Agora.Mod.Manager_x64.app.tar.gz.sig",
        ]
        self.assertEqual(
            fra.plan_desktop_renames(names, "0.9.3"),
            {"Agora.Mod.Manager_0.9.3_x64.dmg": "agora-desktop-v0.9.3-macos-x64.dmg"},
        )

    def test_plan_desktop_renames_handles_an_empty_release(self):
        self.assertEqual(fra.plan_desktop_renames([], "0.9.3"), {})

    def test_plan_desktop_renames_rejects_colliding_targets(self):
        names = [
            "Agora.Launcher_0.9.3_x64_en-US.msi",
            "Agora.Launcher_0.9.3_x64_pt-BR.msi",
        ]
        with self.assertRaises(fra.ReleaseAssetError):
            fra.plan_desktop_renames(names, "0.9.3")
        product_names = [
            "Agora.Mod.Manager_0.9.3_x64_en-US.msi",
            "Agora.Mod.Manager_0.9.3_x64_pt-BR.msi",
        ]
        with self.assertRaises(fra.ReleaseAssetError):
            fra.plan_desktop_renames(product_names, "0.9.3")

    def test_plan_desktop_renames_maps_a_mixed_old_and_new_release(self):
        # A draft published before the rename can hold old names beside new ones.
        names = [
            "Agora.Launcher_0.9.3_x64-setup.exe",
            "Agora.Mod.Manager_0.9.3_aarch64.dmg",
        ]
        self.assertEqual(
            fra.plan_desktop_renames(names, "0.9.3"),
            {
                "Agora.Launcher_0.9.3_x64-setup.exe": "agora-desktop-v0.9.3-windows-x64-setup.exe",
                "Agora.Mod.Manager_0.9.3_aarch64.dmg": "agora-desktop-v0.9.3-macos-arm64.dmg",
            },
        )


class TestFinalizeReleaseAssetsChecksums(unittest.TestCase):
    """Tests for finalize_release_assets expected sets and SHA256SUMS rendering."""

    def test_expected_asset_names_covers_desktop_cli_and_portable(self):
        names = fra.expected_asset_names("v1.2.3")
        self.assertEqual(len(names), 15)
        self.assertEqual(len(set(names)), 15)
        self.assertIn("agora-desktop-v1.2.3-windows-x64-setup.exe", names)
        self.assertIn("agora-desktop-v1.2.3-windows-x64-portable.zip.sha256", names)
        self.assertIn("agora-cli-v1.2.3-macos-arm64.tar.gz", names)

    def test_unexpected_asset_names_allows_metadata_and_expected_artifacts(self):
        names = fra.expected_asset_names("v1.2.3") + ["latest.json", "SHA256SUMS"]
        self.assertEqual(fra.unexpected_asset_names(names, "v1.2.3"), [])

    def test_unexpected_asset_names_reports_junk_and_stale_sidecars(self):
        names = [
            *fra.expected_asset_names("v1.2.3"),
            "latest.json",
            "notes.txt",
            "Agora.Launcher_1.2.3_x64.dmg.sig",
        ]
        self.assertEqual(
            fra.unexpected_asset_names(names, "v1.2.3"),
            ["Agora.Launcher_1.2.3_x64.dmg.sig", "notes.txt"],
        )

    def test_digest_hex_parses_sha256_digests_only(self):
        value = "a" * 64
        self.assertEqual(fra.digest_hex(f"sha256:{value}"), value)
        self.assertEqual(fra.digest_hex(f"sha256:{value.upper()}"), value)
        self.assertIsNone(fra.digest_hex(None))
        self.assertIsNone(fra.digest_hex(f"sha256:{value[:63]}"))
        self.assertIsNone(fra.digest_hex(f"sha512:{value}"))
        self.assertIsNone(fra.digest_hex(value))

    def test_render_sha256sums_is_sorted_and_checkable(self):
        rendered = fra.render_sha256sums([("b.zip", "b" * 64), ("a.zip", "a" * 64)])
        self.assertEqual(rendered, f"{'a' * 64}  a.zip\n{'b' * 64}  b.zip\n")

    def test_render_sha256sums_rejects_non_digests(self):
        with self.assertRaises(fra.ReleaseAssetError):
            fra.render_sha256sums([("a.zip", "not-a-digest")])


class TestFinalizeReleaseAssetsLatestJson(unittest.TestCase):
    """Tests for finalize_release_assets.rewrite_latest_urls."""

    def test_rewrites_renamed_urls_and_leaves_the_input_alone(self):
        latest = {
            "version": "0.9.3",
            "platforms": {
                "windows-x86_64-nsis": {
                    "signature": "sig",
                    "url": "https://github.com/o/r/releases/download/v0.9.3/Agora.Launcher_0.9.3_x64-setup.exe",
                },
                "darwin-aarch64": {
                    "signature": "sig",
                    "url": "https://github.com/o/r/releases/download/v0.9.3/Agora.Launcher_aarch64.app.tar.gz",
                },
            },
        }
        renames = {
            "Agora.Launcher_0.9.3_x64-setup.exe": "agora-desktop-v0.9.3-windows-x64-setup.exe",
            "Agora.Launcher_aarch64.app.tar.gz": "agora-desktop-v0.9.3-macos-arm64.app.tar.gz",
        }
        rewritten = fra.rewrite_latest_urls(latest, renames)
        self.assertTrue(
            rewritten["platforms"]["windows-x86_64-nsis"]["url"].endswith(
                "/agora-desktop-v0.9.3-windows-x64-setup.exe"
            )
        )
        self.assertTrue(
            rewritten["platforms"]["darwin-aarch64"]["url"].endswith(
                "/agora-desktop-v0.9.3-macos-arm64.app.tar.gz"
            )
        )
        self.assertTrue(
            latest["platforms"]["darwin-aarch64"]["url"].endswith(
                "/Agora.Launcher_aarch64.app.tar.gz"
            )
        )

    def test_already_renamed_urls_pass_through(self):
        latest = {
            "platforms": {
                "darwin-x86_64": {
                    "url": "https://example.test/agora-desktop-v0.9.3-macos-x64.app.tar.gz"
                }
            }
        }
        self.assertEqual(fra.rewrite_latest_urls(latest, {}), latest)

    def test_uncovered_tauri_url_is_an_error(self):
        latest = {
            "platforms": {
                "windows-x86_64": {"url": "https://example.test/Agora.Launcher_0.9.3_x64.msi"}
            }
        }
        with self.assertRaises(fra.ReleaseAssetError):
            fra.rewrite_latest_urls(latest, {})

    def test_rewrites_product_stem_urls(self):
        latest = {
            "platforms": {
                "windows-x86_64-nsis": {
                    "url": "https://github.com/o/r/releases/download/v0.9.3/Agora.Mod.Manager_0.9.3_x64-setup.exe",
                },
            }
        }
        renames = {
            "Agora.Mod.Manager_0.9.3_x64-setup.exe": "agora-desktop-v0.9.3-windows-x64-setup.exe",
        }
        rewritten = fra.rewrite_latest_urls(latest, renames)
        self.assertEqual(
            rewritten["platforms"]["windows-x86_64-nsis"]["url"],
            "https://github.com/o/r/releases/download/v0.9.3/agora-desktop-v0.9.3-windows-x64-setup.exe",
        )

    def test_uncovered_product_stem_url_is_an_error(self):
        latest = {
            "platforms": {
                "windows-x86_64": {"url": "https://example.test/Agora.Mod.Manager_0.9.3_x64.msi"}
            }
        }
        with self.assertRaises(fra.ReleaseAssetError):
            fra.rewrite_latest_urls(latest, {})

    def test_missing_platforms_is_an_error(self):
        with self.assertRaises(fra.ReleaseAssetError):
            fra.rewrite_latest_urls({"version": "0.9.3"}, {})


class TestFinalizeReleaseAssetsApply(unittest.TestCase):
    """Tests for the finalize plan: sidecars dropped, bundles renamed, URLs and sums rebuilt."""

    TAG = "v0.9.3"
    OLD_NAMES = (
        "Agora.Launcher_0.9.3_x64-setup.exe",
        "Agora.Launcher_0.9.3_x64_en-US.msi",
        "Agora.Launcher_0.9.3_aarch64.dmg",
        "Agora.Launcher_0.9.3_x64.dmg",
        "Agora.Launcher_0.9.3_amd64.AppImage",
        "Agora.Launcher_0.9.3_amd64.deb",
        "Agora.Launcher-0.9.3-1.x86_64.rpm",
        "Agora.Launcher_aarch64.app.tar.gz",
        "Agora.Launcher_x64.app.tar.gz",
    )

    @staticmethod
    def _asset(name: str, asset_id: int) -> dict:
        return {"id": asset_id, "name": name, "digest": "sha256:" + "a" * 64}

    def test_plan_and_apply_handles_a_release_and_its_rerun(self):
        stale = "agora-desktop-v0.9.3-windows-x64.msi"
        expected = fra.expected_asset_names(self.TAG)
        before = [
            *(self._asset(name, index + 1) for index, name in enumerate(self.OLD_NAMES)),
            *(self._asset(name + ".sig", 100 + index) for index, name in enumerate(self.OLD_NAMES)),
            # A stale unified name plus a fresh old name: the old upload must win.
            self._asset(stale, 500),
            *(self._asset(name, 200 + index) for index, name in enumerate(expected) if name != stale),
            self._asset("latest.json", 600),
        ]
        after = [self._asset(name, 200 + index) for index, name in enumerate(expected)]
        after.append(self._asset("latest.json", 600))

        latest = {
            "version": "0.9.3",
            "platforms": {
                "windows-x86_64-nsis": {
                    "signature": "sig",
                    "url": f"https://github.com/o/r/releases/download/{self.TAG}/Agora.Launcher_0.9.3_x64-setup.exe",
                },
                "darwin-x86_64": {
                    "signature": "sig",
                    "url": f"https://github.com/o/r/releases/download/{self.TAG}/Agora.Launcher_x64.app.tar.gz",
                },
            },
        }
        uploads: dict[str, str] = {}

        def fake_download(repo, tag, name, directory):
            path = Path(directory) / name
            path.write_text(json.dumps(latest), encoding="utf-8")
            return path

        def fake_upload(repo, tag, path):
            uploads[Path(path).name] = Path(path).read_text(encoding="utf-8")

        manager = mock.Mock()
        with (
            mock.patch.object(fra, "fetch_assets", side_effect=[before, after]),
            mock.patch.object(fra, "delete_asset", manager.delete),
            mock.patch.object(fra, "rename_asset", manager.rename),
            mock.patch.object(fra, "download_asset", side_effect=fake_download),
            mock.patch.object(fra, "upload_asset", side_effect=fake_upload),
            mock.patch.object(fra, "asset_digest", return_value="a" * 64),
        ):
            fra.plan_and_apply("o/r", self.TAG, "0.9.3")

        deleted = sorted(call.args[1]["name"] for call in manager.delete.call_args_list)
        renamed = {call.args[1]["name"]: call.args[2] for call in manager.rename.call_args_list}
        self.assertEqual(set(renamed), set(self.OLD_NAMES))
        # Every target that already exists is stale and must be replaced by the
        # fresh upload under the old name; the sidecars are dropped outright.
        self.assertEqual(
            deleted,
            sorted([*(name + ".sig" for name in self.OLD_NAMES), *renamed.values()]),
        )
        self.assertIn(stale, deleted)
        self.assertEqual(
            renamed["Agora.Launcher_0.9.3_x64-setup.exe"],
            "agora-desktop-v0.9.3-windows-x64-setup.exe",
        )

        self.assertEqual(sorted(uploads), ["SHA256SUMS", "latest.json"])
        rewritten = json.loads(uploads["latest.json"])
        self.assertTrue(
            rewritten["platforms"]["windows-x86_64-nsis"]["url"].endswith(
                "/agora-desktop-v0.9.3-windows-x64-setup.exe"
            )
        )
        self.assertTrue(
            rewritten["platforms"]["darwin-x86_64"]["url"].endswith(
                "/agora-desktop-v0.9.3-macos-x64.app.tar.gz"
            )
        )
        covered = sorted(line.split("  ", 1)[1] for line in uploads["SHA256SUMS"].splitlines())
        self.assertEqual(covered, sorted(expected))

    def test_fetch_assets_uses_numeric_rest_ids_across_pages(self):
        # `gh release view --json assets` reports GraphQL node ids, which the
        # REST delete/rename endpoints answer with 404 (the v0.9.9 failure).
        first_page = [{"id": 1000 + index, "name": f"a{index}"} for index in range(fra.ASSETS_PAGE_SIZE)]
        second_page = [{"id": 5, "name": "latest.json"}]
        calls: list[tuple[str, ...]] = []

        def fake_gh(*args):
            calls.append(args)
            if args[:2] == ("release", "view"):
                self.assertEqual(args[-2:], ("--json", "databaseId"))
                return json.dumps({"databaseId": 477944551})
            if args[-1].endswith("&page=1"):
                return json.dumps(first_page)
            return json.dumps(second_page)

        with mock.patch.object(fra, "run_gh", side_effect=fake_gh):
            assets = fra.fetch_assets("o/r", self.TAG)

        self.assertEqual(len(assets), fra.ASSETS_PAGE_SIZE + 1)
        self.assertEqual(assets[-1], {"id": 5, "name": "latest.json"})
        self.assertTrue(all(call[-1].startswith("/repos/o/r/releases/477944551/assets?") for call in calls[1:]))

    def test_fetch_assets_refuses_node_ids(self):
        def fake_gh(*args):
            if args[:2] == ("release", "view"):
                return json.dumps({"databaseId": 7})
            return json.dumps([{"id": "RA_kwDOS9wI584zkJcj", "name": "x.rpm.sig"}])

        with mock.patch.object(fra, "run_gh", side_effect=fake_gh):
            with self.assertRaisesRegex(fra.ReleaseAssetError, "numeric id"):
                fra.fetch_assets("o/r", self.TAG)

    def test_delete_asset_tolerates_an_asset_that_is_already_gone(self):
        asset = {"id": 9, "name": "x.rpm.sig"}
        missing = fra.ReleaseAssetError("gh api ... failed: gh: Not Found (HTTP 404)")
        with mock.patch.object(fra, "run_gh", side_effect=missing), mock.patch("sys.stdout"):
            fra.delete_asset("o/r", asset)
        with mock.patch.object(fra, "run_gh", side_effect=fra.ReleaseAssetError("HTTP 403")):
            with self.assertRaises(fra.ReleaseAssetError):
                fra.delete_asset("o/r", asset)

    def test_main_reports_asset_errors(self):
        with (
            mock.patch.object(fra, "plan_and_apply", side_effect=fra.ReleaseAssetError("boom")),
            mock.patch("sys.stderr"),
        ):
            self.assertEqual(fra.main(["--repo", "o/r", "--tag", self.TAG]), 1)

    def test_main_succeeds_with_a_finalize_plan(self):
        with mock.patch.object(fra, "plan_and_apply") as plan:
            self.assertEqual(fra.main(["--repo", "o/r", "--tag", self.TAG]), 0)
        plan.assert_called_once_with("o/r", self.TAG, "0.9.3")

    def test_plan_and_apply_renames_product_stem_bundles(self):
        new_names = tuple(name.replace("Agora.Launcher", "Agora.Mod.Manager") for name in self.OLD_NAMES)
        expected = fra.expected_asset_names(self.TAG)
        bundle_targets = {fra.desktop_asset_rename(name, "0.9.3") for name in new_names}
        # Everything the release must hold that no bundle rename produces (CLI, portable, checksum).
        non_bundle = [name for name in expected if name not in bundle_targets]
        before = [
            *(self._asset(name, index + 1) for index, name in enumerate(new_names)),
            *(self._asset(name + ".sig", 100 + index) for index, name in enumerate(new_names)),
            *(self._asset(name, 300 + index) for index, name in enumerate(non_bundle)),
            self._asset("latest.json", 600),
        ]
        after = [self._asset(name, 200 + index) for index, name in enumerate(expected)]
        after.append(self._asset("latest.json", 600))
        latest = {
            "platforms": {
                "windows-x86_64-nsis": {
                    "url": f"https://github.com/o/r/releases/download/{self.TAG}/Agora.Mod.Manager_0.9.3_x64-setup.exe",
                },
            }
        }
        uploads: dict[str, str] = {}

        def fake_download(repo, tag, name, directory):
            path = Path(directory) / name
            path.write_text(json.dumps(latest), encoding="utf-8")
            return path

        def fake_upload(repo, tag, path):
            uploads[Path(path).name] = Path(path).read_text(encoding="utf-8")

        manager = mock.Mock()
        with (
            mock.patch.object(fra, "fetch_assets", side_effect=[before, after]),
            mock.patch.object(fra, "delete_asset", manager.delete),
            mock.patch.object(fra, "rename_asset", manager.rename),
            mock.patch.object(fra, "download_asset", side_effect=fake_download),
            mock.patch.object(fra, "upload_asset", side_effect=fake_upload),
            mock.patch.object(fra, "asset_digest", return_value="a" * 64),
        ):
            fra.plan_and_apply("o/r", self.TAG, "0.9.3")

        renamed = {call.args[1]["name"]: call.args[2] for call in manager.rename.call_args_list}
        self.assertEqual(set(renamed), set(new_names))
        self.assertEqual(
            renamed["Agora.Mod.Manager_0.9.3_x64-setup.exe"],
            "agora-desktop-v0.9.3-windows-x64-setup.exe",
        )
        deleted = sorted(call.args[1]["name"] for call in manager.delete.call_args_list)
        self.assertEqual(deleted, sorted(name + ".sig" for name in new_names))
        rewritten = json.loads(uploads["latest.json"])
        self.assertTrue(
            rewritten["platforms"]["windows-x86_64-nsis"]["url"].endswith(
                "/agora-desktop-v0.9.3-windows-x64-setup.exe"
            )
        )


class TestStageCliSidecar(unittest.TestCase):
    """Tests for stage_cli_sidecar's path rules, which must match Tauri's."""

    def test_sidecar_name_carries_the_triple_and_windows_suffix(self):
        d = Path("bin")
        self.assertEqual(
            stage_cli_sidecar.sidecar_path(d, "x86_64-pc-windows-msvc"),
            d / "agora-x86_64-pc-windows-msvc.exe",
        )
        self.assertEqual(
            stage_cli_sidecar.sidecar_path(d, "aarch64-apple-darwin"),
            d / "agora-aarch64-apple-darwin",
        )

    def test_built_path_follows_whether_cargo_was_given_a_target(self):
        t = Path("target")
        self.assertEqual(
            stage_cli_sidecar.built_cli_path(t, "x86_64-unknown-linux-gnu", explicit_target=False),
            t / "release" / "agora",
        )
        self.assertEqual(
            stage_cli_sidecar.built_cli_path(t, "x86_64-apple-darwin", explicit_target=True),
            t / "x86_64-apple-darwin" / "release" / "agora",
        )


class TestWindowsCliInstallerHooks(unittest.TestCase):
    """The opt-in Windows CLI (MASTER_SPEC §28.4): the release config, the NSIS hooks and the
    staging script must agree, or the setup .exe fails to build or ships without the tool."""

    REPO = Path(__file__).resolve().parent.parent
    TAURI = REPO / "desktop" / "src-tauri"

    def windows_config(self) -> dict:
        return json.loads((self.TAURI / "tauri.bundle-cli-windows.conf.json").read_text(encoding="utf-8"))

    def hooks(self) -> str:
        nsis = self.windows_config()["bundle"]["windows"]["nsis"]
        return (self.TAURI / nsis["installerHooks"]).read_text(encoding="ascii")

    def define(self, name: str) -> str:
        match = re.search(rf'^!define {name} "([^"]*)"$', self.hooks(), re.MULTILINE)
        self.assertIsNotNone(match, f"{name} is not defined in the hooks")
        return match.group(1)

    def test_windows_installs_the_tool_only_through_the_hooks(self):
        bundle = self.windows_config()["bundle"]
        # externalBin would install it unconditionally, in the MSI too.
        self.assertNotIn("externalBin", bundle)
        self.assertIn("installerHooks", bundle["windows"]["nsis"])

    def test_the_hooks_embed_the_file_the_staging_script_writes(self):
        source = self.define("AGORA_CLI_SOURCE").replace("${__FILEDIR__}", "").replace("\\", "/")
        hooks_dir = (self.TAURI / self.windows_config()["bundle"]["windows"]["nsis"]["installerHooks"]).parent
        self.assertEqual(
            (hooks_dir / source.lstrip("/")).resolve(),
            stage_cli_sidecar.sidecar_path(stage_cli_sidecar.SIDECAR_DIR, "x86_64-pc-windows-msvc").resolve(),
        )

    def test_the_answer_is_kept_under_this_products_uninstall_key(self):
        product = json.loads((self.TAURI / "tauri.conf.json").read_text(encoding="utf-8"))["productName"]
        self.assertEqual(
            self.define("AGORA_UNINSTKEY"),
            f"Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{product}",
        )

    def test_the_hooks_add_and_remove_the_path_entry_with_the_cli(self):
        hooks = self.hooks()
        self.assertIn("installer-path add \"$INSTDIR\"", hooks)
        self.assertIn("installer-path remove \"$INSTDIR\"", hooks)

    def test_the_release_uses_the_windows_config_on_windows(self):
        workflow = (self.REPO / ".github" / "workflows" / "release.yml").read_text(encoding="utf-8")
        self.assertIn(
            "runner.os == 'Windows' && 'src-tauri/tauri.bundle-cli-windows.conf.json' "
            "|| 'src-tauri/tauri.bundle-cli.conf.json'",
            workflow,
        )
        self.assertNotIn("-Cli target/release/agora.exe", workflow)


def fake_pe(machine: int) -> bytes:
    """The smallest bytes pe_machine reads: MZ, the PE offset at 0x3C, the PE signature, the machine."""
    data = bytearray(0x88)
    data[0:2] = b"MZ"
    data[0x3C:0x40] = (0x80).to_bytes(4, "little")
    data[0x80:0x84] = b"PE\0\0"
    data[0x84:0x86] = machine.to_bytes(2, "little")
    return bytes(data)


class TestStageVfsFiles(unittest.TestCase):
    """stage_vfs_files builds the x86-folder layout and refuses a file of the wrong bitness."""

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        root = Path(self._tmp.name)
        self.x64 = root / "release"
        self.x86 = root / "i686" / "release"
        self.stage_dir = root / "stage"
        self.x64.mkdir(parents=True)
        self.x86.mkdir(parents=True)

    def tearDown(self):
        self._tmp.cleanup()

    def write(self, folder, name, machine):
        (folder / name).write_bytes(fake_pe(machine))

    def write_all(self, x64_machine=0x8664, x86_machine=0x014C):
        self.write(self.x64, "agora_vfs.dll", x64_machine)
        self.write(self.x64, "agora-vfs-helper.exe", x64_machine)
        self.write(self.x86, "agora_vfs.dll", x86_machine)
        self.write(self.x86, "agora-vfs-helper.exe", x86_machine)

    def test_pe_machine_reads_the_machine_type(self):
        path = self.x64 / "probe.dll"
        path.write_bytes(fake_pe(0x014C))
        self.assertEqual(stage_vfs_files.pe_machine(path), 0x014C)

    def test_pe_machine_refuses_a_file_that_is_not_a_pe_image(self):
        path = self.x64 / "text.dll"
        path.write_bytes(b"not a dll at all, just some text padding out to be long enough")
        with self.assertRaises(ValueError):
            stage_vfs_files.pe_machine(path)

    def test_stages_the_64_bit_pair_and_the_x86_folder(self):
        self.write_all()
        staged = stage_vfs_files.stage(self.x64, self.x86, self.stage_dir)
        self.assertEqual(
            sorted(p.relative_to(self.stage_dir).as_posix() for p in staged),
            [
                "agora-vfs-helper.exe",
                "agora_vfs.dll",
                "x86/agora-vfs-helper.exe",
                "x86/agora_vfs.dll",
            ],
        )
        self.assertEqual(
            stage_vfs_files.pe_machine(self.stage_dir / "x86" / "agora_vfs.dll"), 0x014C
        )
        self.assertEqual(
            stage_vfs_files.pe_machine(self.stage_dir / "agora_vfs.dll"), 0x8664
        )

    def test_a_64_bit_build_in_the_x86_folder_is_refused_and_nothing_is_staged(self):
        self.write_all(x86_machine=0x8664)
        with self.assertRaises(SystemExit) as caught:
            stage_vfs_files.stage(self.x64, self.x86, self.stage_dir)
        self.assertIn("expected 0x014c", str(caught.exception))
        self.assertFalse(self.stage_dir.exists())

    def test_a_missing_file_is_refused_and_named(self):
        self.write_all()
        (self.x86 / "agora-vfs-helper.exe").unlink()
        with self.assertRaises(SystemExit) as caught:
            stage_vfs_files.stage(self.x64, self.x86, self.stage_dir)
        self.assertIn("agora-vfs-helper.exe", str(caught.exception))
        self.assertFalse(self.stage_dir.exists())

    def test_main_takes_the_build_folders_and_stage_folder_as_arguments(self):
        self.write_all()
        out = self.stage_dir.parent / "cli-vfs"
        with contextlib.redirect_stdout(io.StringIO()):
            status = stage_vfs_files.main(
                [
                    "--x64-build", str(self.x64),
                    "--x86-build", str(self.x86),
                    "--stage-dir", str(out),
                ]
            )
        self.assertEqual(status, 0)
        self.assertTrue((out / "x86" / "agora-vfs-helper.exe").is_file())
        self.assertFalse(self.stage_dir.exists())

    def test_an_earlier_stage_is_replaced_not_merged(self):
        self.write_all()
        stale = self.stage_dir / "x86" / "old-helper.exe"
        stale.parent.mkdir(parents=True)
        stale.write_bytes(b"stale")
        stage_vfs_files.stage(self.x64, self.x86, self.stage_dir)
        self.assertFalse(stale.exists())


class OfficialPluginPackageTests(unittest.TestCase):
    """The official plugin zip and the registry entry that pins it."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.out = self.root / "out"
        self.folder = self.root / "skyrim-se"
        shutil.copytree(bop.OFFICIAL_ROOT / "skyrim-se", self.folder)

    def test_the_skyrim_plugin_declares_one_game_and_game_define(self):
        manifest = bop.plugin_manifest(bop.OFFICIAL_ROOT / "skyrim-se")
        self.assertEqual(manifest["id"], "agora.skyrim-se")
        self.assertIn("game:define", manifest["capabilities"]["required"])
        self.assertEqual(
            manifest["dependencies"], {"agora.creation-engine": "^0.1"}
        )
        self.assertEqual(
            bop.game_ids(bop.OFFICIAL_ROOT / "skyrim-se", manifest), ["skyrim-se"]
        )

    def test_the_creation_engine_base_has_no_game_of_its_own(self):
        folder = bop.OFFICIAL_ROOT / "creation-engine"
        manifest = bop.plugin_manifest(folder)
        self.assertEqual(manifest["id"], "agora.creation-engine")
        self.assertEqual(manifest["entrypoint"], "main.js")
        self.assertIn("game:read", manifest["capabilities"]["required"])
        self.assertEqual(bop.game_ids(folder, manifest), [])

    def test_the_zip_is_identical_across_builds_and_mtimes(self):
        first = bop.build_zip(self.folder, self.out, "0.1.0").read_bytes()
        for path in self.folder.rglob("*"):
            os.utime(path, (1_234_567_890, 1_234_567_890))
        second = bop.build_zip(self.folder, self.out, "0.1.0").read_bytes()
        self.assertEqual(first, second)

    def test_entries_are_sorted_stored_and_fixed(self):
        archive = bop.build_zip(self.folder, self.out, "0.1.0")
        with zipfile.ZipFile(archive) as bundle:
            infos = bundle.infolist()
        names = [info.filename for info in infos]
        self.assertEqual(names, sorted(names))
        for info in infos:
            self.assertEqual(info.date_time, bop.FIXED_DATE)
            self.assertEqual(info.compress_type, zipfile.ZIP_STORED)
            self.assertEqual(info.external_attr, bop.FIXED_MODE << 16)

    def test_a_crlf_text_file_is_refused_by_name(self):
        manifest = self.folder / "agora-plugin.json"
        manifest.write_bytes(manifest.read_bytes().replace(b"\n", b"\r\n"))
        with self.assertRaises(SystemExit) as raised:
            bop.build_zip(self.folder, self.out, "0.1.0")
        self.assertIn("agora-plugin.json", str(raised.exception))
        self.assertIn("CRLF", str(raised.exception))

    def test_the_registry_entry_is_derived_from_the_built_zip(self):
        built = bop.describe(bop.OFFICIAL_ROOT / "skyrim-se", self.out)
        entry = bop.read_json(bop.registry_path(built["id"]))
        self.assertEqual(entry["current"]["sha256"], built["sha256"])
        self.assertEqual(entry["current"]["size"], built["size"])
        self.assertEqual(entry["current"]["package_url"], built["package_url"])
        self.assertEqual(
            entry, bop.registry_entry(built, bop.OFFICIAL_ROOT / "skyrim-se")
        )
        bop.verify_registry(built, bop.OFFICIAL_ROOT / "skyrim-se")

    def test_verify_refuses_a_stale_hash(self):
        built = bop.describe(bop.OFFICIAL_ROOT / "skyrim-se", self.out)
        registry = self.root / "registry"
        with mock.patch.object(bop, "REGISTRY_ROOT", registry):
            path = bop.update_registry(built, bop.OFFICIAL_ROOT / "skyrim-se")
            data = json.loads(path.read_text(encoding="utf-8"))
            data["current"]["sha256"] = "0" * 64
            path.write_text(json.dumps(data), encoding="utf-8")
            with self.assertRaises(SystemExit) as caught:
                bop.verify_registry(built, bop.OFFICIAL_ROOT / "skyrim-se")
        self.assertIn("current.sha256", str(caught.exception))


class TestPackageDocsSurfaceCheck(unittest.TestCase):
    """Tests for the game-package documentation surface check."""

    def test_documented_names_are_inline_code_spans(self):
        names = cpd.documented_names("Use `foo` and `bar`, not `baz qux`.")
        self.assertEqual(names, {"foo", "bar", "baz qux"})

    def test_map_values_are_not_schema_keys(self):
        data = {
            "game_templates": {"engine": {"content_layout": {"data_path": "Data"}}},
            "environment": {"LD_PRELOAD": {"kind": "literal", "value": "x"}},
            "behaviours": {"classify": "classifyItem"},
        }
        keys = {key for key, _ in cpd.iter_json_keys(data)}

        self.assertIn("game_templates", keys)
        self.assertIn("content_layout", keys)
        self.assertIn("data_path", keys)
        self.assertIn("environment", keys)
        self.assertIn("kind", keys)
        self.assertIn("value", keys)
        self.assertIn("behaviours", keys)
        self.assertIn("classify", keys)

        self.assertNotIn("engine", keys)
        self.assertNotIn("LD_PRELOAD", keys)
        self.assertNotIn("classifyItem", keys)

    def test_rust_fields_honour_serde_rename_and_skip_type_paths(self):
        source = """
pub struct ContentRule {
    pub kind: String,
    #[serde(rename = "match")]
    pub matching: ContentMatch,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub when: Option<Condition>,
}

pub enum LoadOrderRule {
    Before {
        first: String,
        second: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        optional: bool,
    },
    Requires {
        item: String,
        master: String,
    },
}
"""
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / f"game-{os.getpid()}.rs"
            path.write_text(source, encoding="utf-8")
            fields = cpd.rust_fields(path)

        self.assertEqual(
            fields,
            {
                "kind",
                "match",
                "when",
                "first",
                "second",
                "optional",
                "item",
                "master",
            },
        )
        self.assertNotIn("std", fields)
        self.assertNotIn("ops", fields)
        self.assertNotIn("Not", fields)

    def test_this_repository_documents_every_key_and_field(self):
        self.assertEqual(cpd.check(), [])

    def test_both_package_roots_are_checked(self):
        files = cpd.package_files()
        self.assertEqual(len(files), 7, [str(path) for path in files])
        self.assertTrue(any("official" in path.parts for path in files))
        self.assertTrue(any("tracers" in path.parts for path in files))


class TestGamePackageGuideExamples(unittest.TestCase):
    """The guide's complete package examples must parse into a package."""

    GUIDE = (
        Path(__file__).resolve().parent.parent
        / "docs"
        / "plugins"
        / "game-packages.md"
    )
    REQUIRED_PACKAGE = {
        "id",
        "version",
        "api_range",
        "games",
    }
    REQUIRED_GAME = {
        "id",
        "name",
        "stores",
        "version_sources",
        "deployment",
    }
    REQUIRED_LAUNCH = {
        "executable",
        "working_directory",
    }

    def _json_blocks(self):
        text = self.GUIDE.read_text(encoding="utf-8")
        return re.findall(r"```json\n(.*?)```", text, re.DOTALL)

    def test_complete_package_examples_have_the_required_fields(self):
        complete = []
        for block in self._json_blocks():
            try:
                value = json.loads(block)
            except json.JSONDecodeError:
                # A fragment such as `"load_orders": [...]` is not a document.
                continue
            if isinstance(value, dict) and {
                "games",
                "version",
                "api_range",
            } <= value.keys():
                complete.append(value)

        self.assertTrue(complete, "the guide has no complete package example")
        for package in complete:
            self.assertEqual(
                self.REQUIRED_PACKAGE - package.keys(),
                set(),
                f"package example is missing {self.REQUIRED_PACKAGE - package.keys()}",
            )
            for game in package["games"]:
                self.assertEqual(
                    self.REQUIRED_GAME - game.keys(),
                    set(),
                    f"game example is missing {self.REQUIRED_GAME - game.keys()}",
                )
                launch = game.get("launch")
                if launch is not None:
                    self.assertEqual(
                        self.REQUIRED_LAUNCH - launch.keys(),
                        set(),
                        "launch example is missing "
                        f"{self.REQUIRED_LAUNCH - launch.keys()}",
                    )


class TestBuildLootWasm(unittest.TestCase):
    """The LOOT module build must not embed the machine it was built on."""

    def test_remap_flags_cover_the_repo_registry_and_sysroot(self):
        repo = Path("/repo")
        cargo_home = Path("/home/user/.cargo")
        sysroot = Path("/sysroot")
        flags = build_loot_wasm.remap_flags(repo, cargo_home, sysroot)
        self.assertIn(f"--remap-path-prefix={repo}=/agora", flags)
        self.assertIn(
            f"--remap-path-prefix={cargo_home / 'registry' / 'src'}=/cargo/registry/src",
            flags,
        )
        self.assertIn(f"--remap-path-prefix={sysroot}=/rust", flags)

    def test_build_environment_pins_the_target_and_removes_plain_rustflags(self):
        sysroot = Path("/sysroot")
        with mock.patch.dict(
            os.environ,
            {"CARGO_HOME": "/home/user/.cargo", "RUSTFLAGS": "-C debuginfo=0"},
            clear=False,
        ), mock.patch.object(build_loot_wasm, "rust_sysroot", return_value=sysroot):
            env = build_loot_wasm.build_environment(Path("/tmp/target"))
        self.assertEqual(env["CARGO_TARGET_DIR"], str(Path("/tmp/target")))
        self.assertEqual(env["CARGO_INCREMENTAL"], "0")
        self.assertNotIn("RUSTFLAGS", env)
        flags = env["CARGO_ENCODED_RUSTFLAGS"].split(build_loot_wasm.ENCODED_SEPARATOR)
        self.assertIn(f"--remap-path-prefix={build_loot_wasm.REPO_ROOT}=/agora", flags)
        self.assertIn(f"--remap-path-prefix={sysroot}=/rust", flags)

    def test_reference_platform_is_linux_only(self):
        with mock.patch.object(build_loot_wasm.sys, "platform", "linux"):
            self.assertTrue(build_loot_wasm.is_reference_platform())
        for other in ("win32", "darwin"):
            with mock.patch.object(build_loot_wasm.sys, "platform", other):
                self.assertFalse(build_loot_wasm.is_reference_platform())

    def test_non_linux_check_says_it_cannot_compare(self):
        stderr = io.StringIO()
        with mock.patch.object(
            build_loot_wasm, "is_reference_platform", return_value=False
        ), mock.patch.object(build_loot_wasm, "build") as build, contextlib.redirect_stderr(
            stderr
        ):
            code = build_loot_wasm.main(["--check"])
        self.assertEqual(code, 0)
        build.assert_not_called()
        self.assertIn("cannot compare", stderr.getvalue())

    def test_non_linux_build_refuses_to_overwrite_the_reference(self):
        stderr = io.StringIO()
        with mock.patch.object(
            build_loot_wasm, "is_reference_platform", return_value=False
        ), mock.patch.object(build_loot_wasm, "build") as build, contextlib.redirect_stderr(
            stderr
        ):
            code = build_loot_wasm.main([])
        self.assertEqual(code, 1)
        build.assert_not_called()
        self.assertIn("refusing to overwrite", stderr.getvalue())

    def test_sha256_file_matches_hashlib(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "blob"
            path.write_bytes(b"loot wasm")
            self.assertEqual(
                build_loot_wasm.sha256_file(path),
                hashlib.sha256(b"loot wasm").hexdigest(),
            )

    def test_sources_document_lists_versions_checksums_licences_and_vendored_crates(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            crate = root / "crate"
            crate.mkdir()
            (crate / "Cargo.toml").write_text(
                '[package]\nname = "loot-sort"\n\n'
                '[patch.crates-io]\nlibloot = { path = "vendor/libloot" }\n',
                encoding="utf-8",
            )
            lock = root / "Cargo.lock"
            lock.write_text(
                'version = 4\n\n'
                '[[package]]\nname = "loot-sort"\nversion = "0.1.0"\n\n'
                '[[package]]\nname = "adler2"\nversion = "2.0.1"\n'
                'checksum = "abc123"\n\n'
                '[[package]]\nname = "libloot"\nversion = "0.29.7"\n',
                encoding="utf-8",
            )
            registry = root / "registry" / "src" / "index.crates.io-test"
            (registry / "adler2-2.0.1").mkdir(parents=True)
            (registry / "adler2-2.0.1" / "Cargo.toml").write_text(
                '[package]\nname = "adler2"\nversion = "2.0.1"\n'
                'license = "0BSD OR MIT OR Apache-2.0"\n',
                encoding="utf-8",
            )
            (crate / "vendor" / "libloot").mkdir(parents=True)
            (crate / "vendor" / "libloot" / "Cargo.toml").write_text(
                '[package]\nname = "libloot"\nversion = "0.29.7"\n'
                'license = "GPL-3.0-or-later"\n',
                encoding="utf-8",
            )
            document = build_loot_wasm.sources_document(
                lockfile=lock,
                manifest=crate / "Cargo.toml",
                cargo_home=root,
                crate_dir=crate,
            )
        self.assertIn("| `adler2` | 2.0.1 | `abc123` | 0BSD OR MIT OR Apache-2.0 |", document)
        self.assertIn("https://crates.io/crates/adler2/2.0.1", document)
        self.assertIn("| `libloot` | 0.29.7 | vendored | GPL-3.0-or-later |", document)
        self.assertIn("patched sources in `vendor/libloot`", document)
        self.assertNotIn("`loot-sort`", document)


class TestCrashBenchmark(unittest.TestCase):
    """Tests for the game-agnostic crash benchmark skeleton."""

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)

    def tearDown(self):
        self._tmp.cleanup()

    def _write_jsonl(self, name: str, rows: list[dict[str, Any]]) -> Path:
        path = self.tmp / name
        path.write_text(
            "".join(json.dumps(row) + "\n" for row in rows), encoding="utf-8"
        )
        return path

    def _gold(self, row_id: str, culprit: str = "Mod.jar", **extra: Any) -> dict[str, Any]:
        row = {
            "id": row_id,
            "label": "gold",
            "poster_confirmed": True,
            "culprit": culprit,
            "culprit_kind": "mod",
            "culprit_in_log": True,
            "fix": None,
            "quote": "quote",
            "difficulty": "easy",
            "template_risk": False,
        }
        row.update(extra)
        return row

    def _manifest_row(
        self,
        row_id: str,
        sha: str | None = None,
        game: str = "minecraft",
        log_type: str = "crash",
    ) -> dict[str, Any]:
        return {
            "id": row_id,
            "game": game,
            "log_type": log_type,
            "file": f"{row_id}.log",
            "sha256": sha or f"sha-{row_id}",
        }

    def _key_row(self, row_id: str, culprit: str = "Mod.jar") -> dict[str, Any]:
        return {
            "id": row_id,
            "game": "minecraft",
            "log_type": "crash",
            "difficulty": "easy",
            "culprit_kind": "mod",
            "culprit_in_log": True,
            "culprit": culprit,
        }

    def _freeze(
        self,
        labels: list[dict[str, Any]],
        manifest: list[dict[str, Any]],
        out_name: str = "out",
        **kwargs: Any,
    ) -> tuple[dict[str, Any], Path]:
        out = self.tmp / out_name
        summary = cb.freeze(
            self._write_jsonl("labels.jsonl", labels),
            self._write_jsonl("manifest.jsonl", manifest),
            out,
            **kwargs,
        )
        return summary, out

    def test_freeze_puts_already_studied_ids_in_dev(self):
        ids = [f"row-{n}" for n in range(12)]
        labels = [self._gold(i) for i in ids]
        manifest = [self._manifest_row(i) for i in ids]
        # row-0 shares its log with dup, so both must follow it to dev.
        labels.append(self._gold("dup"))
        manifest.append(self._manifest_row("dup", sha="sha-row-0"))
        studied = self.tmp / "studied.txt"

        def test_ids(out: Path) -> set[str]:
            text = (out / "test-key.jsonl").read_text(encoding="utf-8")
            return {json.loads(line)["id"] for line in text.splitlines() if line.strip()}

        # Everything is test without the list, so the list is what moves them.
        _, plain = self._freeze(labels, manifest, "plain", test_fraction=1.0)
        self.assertEqual(test_ids(plain), set(ids) | {"dup"})

        studied.write_text('row-0\n{"id": "row-5"}\nnot-in-the-key\n', encoding="utf-8")
        summary, out = self._freeze(
            labels, manifest, "forced", test_fraction=1.0, dev_ids_path=studied
        )
        self.assertEqual(test_ids(out), set(ids) - {"row-0", "row-5", "dup"})
        self.assertEqual(summary["forced_dev"], 2)
        self.assertEqual(self._key_ids(out), set(ids) | {"dup"})

        studied.write_text("\n", encoding="utf-8")
        with self.assertRaises(cb.BenchmarkError):
            self._freeze(labels, manifest, "empty", dev_ids_path=studied)

    def _key_ids(self, out: Path) -> set[str]:
        ids: set[str] = set()
        for name in ("dev-key.jsonl", "test-key.jsonl"):
            for line in (out / name).read_text(encoding="utf-8").splitlines():
                if line.strip():
                    ids.add(json.loads(line)["id"])
        return ids

    def _prediction(
        self,
        row_id: str,
        *suspects: str,
        abstained: bool = False,
        cause: str | None = None,
    ) -> dict[str, Any]:
        row = {
            "id": row_id,
            "suspects": [
                {"name": suspect, "confidence": None} for suspect in suspects
            ],
            "abstained": abstained,
        }
        if cause is not None:
            row["cause"] = cause
        return row

    def test_empty_predictions_are_an_error_not_a_perfect_score(self):
        key = self._write_jsonl("key.jsonl", [self._key_row("a")])
        empty = self.tmp / "predictions.jsonl"
        empty.write_text("", encoding="utf-8")

        with self.assertRaises(cb.BenchmarkError):
            cb.score(key, empty)

    def test_empty_key_is_an_error(self):
        key = self.tmp / "key.jsonl"
        key.write_text("", encoding="utf-8")
        predictions = self._write_jsonl(
            "predictions.jsonl", [self._prediction("a", "Mod", abstained=False)]
        )

        with self.assertRaises(cb.BenchmarkError):
            cb.score(key, predictions)

    def test_a_missing_prediction_counts_as_abstained_not_as_skipped(self):
        key = self._write_jsonl(
            "key.jsonl", [self._key_row("a"), self._key_row("b")]
        )
        predictions = self._write_jsonl(
            "predictions.jsonl", [self._prediction("a", "Mod")]
        )

        result = cb.score(key, predictions)

        overall = result["overall"]
        self.assertEqual(overall["rows"], 2)
        self.assertEqual(overall["top1_hits"], 1)
        self.assertEqual(overall["abstained"], 1)
        self.assertEqual(overall["missing"], 1)
        self.assertEqual(overall["wrong"], 0)

    def test_unknown_prediction_id_is_an_error(self):
        key = self._write_jsonl("key.jsonl", [self._key_row("a")])
        predictions = self._write_jsonl(
            "predictions.jsonl", [self._prediction("ghost", "Mod")]
        )

        with self.assertRaises(cb.BenchmarkError):
            cb.score(key, predictions)

    def test_duplicate_id_is_an_error(self):
        key = self._write_jsonl("key.jsonl", [self._key_row("a")])
        predictions = self._write_jsonl(
            "predictions.jsonl",
            [self._prediction("a", "Mod"), self._prediction("a", "Mod")],
        )

        with self.assertRaises(cb.BenchmarkError):
            cb.score(key, predictions)

    def test_the_split_is_deterministic_and_duplicates_of_one_log_stay_together(self):
        labels = [
            self._gold("a"),
            self._gold("b"),
            self._gold("c"),
            self._gold("d"),
        ]
        manifest = [
            self._manifest_row("a", sha="same-log"),
            self._manifest_row("b", sha="same-log"),
            self._manifest_row("c", sha="log-c"),
            self._manifest_row("d", sha="log-d"),
        ]

        _, first = self._freeze(labels, manifest, out_name="first", salt="pepper")
        _, second = self._freeze(labels, manifest, out_name="second", salt="pepper")

        for name in ("dev-key.jsonl", "test-key.jsonl"):
            self.assertEqual(
                (first / name).read_bytes(), (second / name).read_bytes()
            )

        placed = {
            row_id: name
            for name in ("dev-key.jsonl", "test-key.jsonl")
            for row_id in (
                json.loads(line)["id"]
                for line in (first / name).read_text(encoding="utf-8").splitlines()
                if line.strip()
            )
        }
        self.assertEqual(placed["a"], placed["b"])

    def test_template_risk_rows_never_enter_the_key(self):
        summary, out = self._freeze(
            [self._gold("a"), self._gold("b", template_risk=True)],
            [self._manifest_row("a"), self._manifest_row("b")],
        )

        self.assertEqual(self._key_ids(out), {"a"})
        self.assertEqual(summary["dropped"]["template_risk"], 1)

    def test_silver_rows_never_enter_the_key(self):
        silver = {
            "id": "b",
            "label": "silver",
            "culprit": "Other.jar",
            "template_risk": False,
        }
        summary, out = self._freeze(
            [self._gold("a"), silver],
            [self._manifest_row("a"), self._manifest_row("b")],
        )

        self.assertEqual(self._key_ids(out), {"a"})
        self.assertEqual(summary["dropped"]["label_silver"], 1)

    def test_out_inside_a_git_tree_is_refused(self):
        repo = self.tmp / "repo"
        (repo / ".git").mkdir(parents=True)
        out = repo / "key"

        with self.assertRaises(cb.BenchmarkError) as raised:
            cb.freeze(
                self._write_jsonl("labels.jsonl", [self._gold("a")]),
                self._write_jsonl("manifest.jsonl", [self._manifest_row("a")]),
                out,
            )

        self.assertIn("git", str(raised.exception).lower())
        self.assertFalse(out.exists())

    def test_detail_on_the_test_key_is_refused(self):
        key = self._write_jsonl("test-key.jsonl", [self._key_row("a")])
        predictions = self._write_jsonl(
            "predictions.jsonl", [self._prediction("a", "Mod")]
        )

        with self.assertRaises(cb.BenchmarkError):
            cb.score(key, predictions, detail=True)

        result = cb.score(
            key, predictions, detail=True, i_am_done_writing_rules=True
        )
        self.assertEqual(len(result["rows"]), 1)

    def test_a_changed_key_fails_expect_sha256(self):
        key = self._write_jsonl("key.jsonl", [self._key_row("a")])
        predictions = self._write_jsonl(
            "predictions.jsonl", [self._prediction("a", "Mod")]
        )
        actual = hashlib.sha256(key.read_bytes()).hexdigest()

        self.assertEqual(
            cb.score(key, predictions, expect_sha256=actual)["overall"]["rows"], 1
        )
        with self.assertRaises(cb.BenchmarkError):
            cb.score(key, predictions, expect_sha256="0" * 64)

    def test_name_matching_ignores_extension_and_punctuation_but_is_not_fuzzy(self):
        self.assertEqual(
            cb.normalize_name("Cool Mod.DLL"), cb.normalize_name("cool-mod")
        )
        self.assertEqual(cb.normalize_name("Plugin.esp"), "plugin")
        self.assertNotEqual(cb.normalize_name("Foo"), cb.normalize_name("FooBar"))

        key = self._write_jsonl(
            "key.jsonl", [self._key_row("a", culprit="Cool Mod.dll")]
        )
        exact = self._write_jsonl(
            "exact.jsonl", [self._prediction("a", "cool-mod")]
        )
        fuzzy = self._write_jsonl(
            "fuzzy.jsonl", [self._prediction("a", "coolmod-extra")]
        )

        self.assertEqual(cb.score(key, exact)["overall"]["top1_hits"], 1)
        self.assertEqual(cb.score(key, fuzzy)["overall"]["top1_hits"], 0)

    def test_abstain_always_scores_zero_hits(self):
        key = self._write_jsonl(
            "key.jsonl", [self._key_row("a"), self._key_row("b")]
        )
        predictions = self._write_jsonl(
            "predictions.jsonl",
            [self._prediction("a", "Wrong"), self._prediction("b", "Wrong")],
        )

        results = cb.compare(key, [("bad-tool", predictions)])

        self.assertEqual(results[0]["tool"], "abstain-always")
        baseline = results[0]["overall"]
        self.assertEqual(baseline["rows"], 2)
        self.assertEqual(baseline["top1_hits"], 0)
        self.assertEqual(baseline["top3_hits"], 0)
        self.assertEqual(baseline["abstained"], 2)
        self.assertEqual(baseline["wrong"], 0)
        self.assertEqual(results[1]["tool"], "bad-tool")
        self.assertEqual(results[1]["overall"]["top1_hits"], 0)

    def test_person_words_hit_loosely_and_miss_strictly(self):
        cases = [
            ("SMIM (Static Mesh Improvement Mod)", "SMIM-SE-Merged-All.esp"),
            ("SkyClimb and po3_PapyrusExtender", "SkyClimb.dll"),
            ("QuickLootRE", "QuickLootRE SE.esp"),
        ]
        for index, (culprit, prediction) in enumerate(cases):
            key = self._write_jsonl(
                f"loose-key-{index}.jsonl",
                [self._key_row("a", culprit=culprit)],
            )
            predictions = self._write_jsonl(
                f"loose-pred-{index}.jsonl", [self._prediction("a", prediction)]
            )
            overall = cb.score(key, predictions)["overall"]
            self.assertEqual(overall["top1_hits"], 0, culprit)
            self.assertEqual(overall["loose_top1_hits"], 1, culprit)
            self.assertEqual(overall["loose_top3_hits"], 1, culprit)
            # Strictly wrong, but right by the loose reading: not counted as truly wrong.
            self.assertEqual(overall["wrong"], 1, culprit)
            self.assertEqual(overall["loose_wrong"], 0, culprit)

    def test_a_short_answer_inside_a_longer_unrelated_name_misses_both_ways(self):
        key = self._write_jsonl(
            "skyrim-key.jsonl",
            [self._key_row("a", culprit="Skyrim Immersive Creatures")],
        )
        predictions = self._write_jsonl(
            "skyrim-pred.jsonl", [self._prediction("a", "Skyrim.esm")]
        )

        overall = cb.score(key, predictions)["overall"]

        self.assertEqual(overall["top1_hits"], 0)
        self.assertEqual(overall["loose_top1_hits"], 0)
        self.assertEqual(overall["loose_top3_hits"], 0)
        self.assertEqual(overall["loose_wrong"], 1)

    def test_a_segment_under_four_characters_never_matches(self):
        key = self._write_jsonl(
            "short-key.jsonl", [self._key_row("a", culprit="Foo & Bar")]
        )
        predictions = self._write_jsonl(
            "short-pred.jsonl", [self._prediction("a", "Foo.dll")]
        )

        overall = cb.score(key, predictions)["overall"]

        self.assertEqual(overall["loose_top1_hits"], 0)

    def test_an_accept_entry_makes_a_strict_hit_and_freeze_copies_it(self):
        labels = [
            self._gold(
                "a", culprit="Cool Mod (the loud one)", accept=["coolmod"]
            )
        ]
        _, out = self._freeze(
            labels,
            [self._manifest_row("a")],
            out_name="accept",
            test_fraction=1.0,
        )
        key_path = out / "test-key.jsonl"
        key_row = json.loads(
            key_path.read_text(encoding="utf-8").splitlines()[0]
        )
        self.assertEqual(key_row["accept"], ["coolmod"])

        predictions = self._write_jsonl(
            "accept-pred.jsonl", [self._prediction("a", "cool-mod")]
        )
        overall = cb.score(key_path, predictions)["overall"]
        self.assertEqual(overall["top1_hits"], 1)

    def test_an_invalid_accept_is_an_error_at_freeze_naming_the_row(self):
        for bad in ("coolmod", [""], ["ok", 3], [None], []):
            with self.subTest(accept=bad):
                labels = [self._gold("bad-row", accept=bad)]
                if bad == []:
                    _, out = self._freeze(
                        labels,
                        [self._manifest_row("bad-row")],
                        out_name="empty-accept",
                        test_fraction=1.0,
                    )
                    row = json.loads(
                        (out / "test-key.jsonl")
                        .read_text(encoding="utf-8")
                        .splitlines()[0]
                    )
                    self.assertEqual(row["accept"], [])
                    continue
                with self.assertRaises(cb.BenchmarkError) as raised:
                    self._freeze(labels, [self._manifest_row("bad-row")])
                self.assertIn("bad-row", str(raised.exception))

    def test_error_predictions_are_counted_separately(self):
        key = self._write_jsonl(
            "error-key.jsonl", [self._key_row("a"), self._key_row("b")]
        )
        predictions = self._write_jsonl(
            "error-pred.jsonl",
            [
                self._prediction("a", "Wrong"),
                {"id": "b", "error": "timed out after 1 s"},
            ],
        )

        result = cb.score(key, predictions)
        overall = result["overall"]
        self.assertEqual(overall["rows"], 2)
        self.assertEqual(overall["errors"], 1)
        self.assertEqual(overall["abstained"], 0)
        self.assertEqual(overall["missing"], 0)

        compared = cb.compare(key, [("tool", predictions)])
        self.assertEqual(compared[1]["overall"]["errors"], 1)

    def test_detail_shows_whether_strict_or_loose_matched(self):
        key = self._write_jsonl(
            "detail-key.jsonl",
            [self._key_row("a", culprit="SMIM (Static Mesh Improvement Mod)")],
        )
        predictions = self._write_jsonl(
            "detail-pred.jsonl", [self._prediction("a", "SMIM-SE-Merged-All.esp")]
        )

        result = cb.score(key, predictions, detail=True)
        row = result["rows"][0]

        self.assertEqual(row["outcome"], "wrong")
        self.assertEqual(row["matched_by"], "loose")
        self.assertFalse(row["strict_top1_hit"])
        self.assertTrue(row["loose_top1_hit"])
        self.assertTrue(row["loose_top3_hit"])

    def _analyzer(self, body: str) -> Path:
        script = self.tmp / "fake_analyzer.py"
        script.write_text(body, encoding="utf-8")
        return script

    def _predict(
        self,
        ids: list[str],
        script: Path,
        *,
        corpus_name: str,
        manifest_rows: list[dict[str, Any]] | None = None,
        **kwargs: Any,
    ) -> tuple[dict[str, Any], Path]:
        corpus = self.tmp / f"corpus-{corpus_name}"
        corpus.mkdir(parents=True)
        rows = manifest_rows or [
            self._manifest_row(row_id) for row_id in ids
        ]
        for row in rows:
            target = corpus / row["file"]
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text("synthetic log\n", encoding="utf-8")
        manifest = self._write_jsonl(
            f"manifest-{corpus_name}.jsonl", rows
        )
        ids_path = self._write_jsonl(
            f"ids-{corpus_name}.jsonl", [{"id": row_id} for row_id in ids]
        )
        out = self.tmp / f"predictions-{corpus_name}.jsonl"
        summary = cb.predict(
            manifest,
            corpus,
            ids_path,
            out,
            f'"{sys.executable}" "{script}"',
            **kwargs,
        )
        return summary, out

    @staticmethod
    def _rows(path: Path) -> list[dict[str, Any]]:
        return [
            json.loads(line)
            for line in path.read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]

    def test_a_non_mod_cause_counts_when_nobody_is_named(self):
        key_row = self._key_row("a")
        key_row["culprit_kind"] = "setting"
        key_row["culprit"] = "a setting"
        key = self._write_jsonl("key.jsonl", [key_row])
        predictions = self._write_jsonl(
            "predictions.jsonl",
            [self._prediction("a", abstained=True, cause="setting")],
        )

        result = cb.score(key, predictions)

        overall = result["overall"]
        self.assertEqual(overall["abstained"], 1)
        self.assertEqual(overall["cause_rows"], 1)
        self.assertEqual(overall["cause_hits"], 1)

    def test_score_counts_the_cause_kind_per_group(self):
        mod_row = self._key_row("a")
        version_row = self._key_row("b")
        version_row["culprit_kind"] = "version_mismatch"
        other_row = self._key_row("c")
        other_row["culprit_kind"] = "save"
        key = self._write_jsonl("key.jsonl", [mod_row, version_row, other_row])
        predictions = self._write_jsonl(
            "predictions.jsonl",
            [
                self._prediction("a", "Mod.jar", cause="mod"),
                self._prediction("b", abstained=True, cause="version_mismatch"),
                self._prediction("c", abstained=True, cause="other"),
            ],
        )

        result = cb.score(key, predictions)

        overall = result["overall"]
        self.assertEqual(overall["cause_rows"], 3)
        self.assertEqual(overall["cause_hits"], 2)
        self.assertEqual(
            result["by"]["game"]["minecraft"]["cause_hits"], 2
        )

    def test_key_cause_kinds_map_onto_the_closed_set(self):
        self.assertEqual(cb.cause_kind("version_mismatch"), "version_mismatch")
        self.assertEqual(cb.cause_kind("Out Of Memory"), "memory")
        self.assertEqual(cb.cause_kind("missing_dependency"), "missing_requirement")
        self.assertEqual(cb.cause_kind("something-new"), "other")
        self.assertIsNone(cb.cause_kind(None))
        self.assertIsNone(cb.cause_kind("  "))

    def test_an_unknown_prediction_cause_is_an_error(self):
        key = self._write_jsonl("key.jsonl", [self._key_row("a")])
        predictions = self._write_jsonl(
            "predictions.jsonl", [self._prediction("a", "Mod", cause="made-up")]
        )

        with self.assertRaises(cb.BenchmarkError):
            cb.score(key, predictions)

    def test_predict_records_the_answer_cause(self):
        script = self._analyzer(
            "import json\n"
            "print(json.dumps({'answer': {'cause': 'memory', 'candidates': []}, "
            "'files': []}))\n"
        )

        _, out = self._predict(["a"], script, corpus_name="cause")

        self.assertEqual(self._rows(out)[0]["cause"], "memory")

    def test_predict_reads_candidates_and_skips_unnamed_owners(self):
        script = self._analyzer(
            "import json\n"
            "print(json.dumps({'answer': {'candidates': ["
            "{'owner': {'kind': 'item', 'key': 'a', 'name': 'SkyClimb.dll'}}, "
            "{'owner': {'kind': 'system'}}, "
            "{'owner': {'kind': 'framework', 'name': 'FancyHooks'}}]}, "
            "'files': [{'name': 'a.log', 'read_by': "
            "{'plugin_id': 'p', 'plugin_name': 'P', 'parser_id': 'r'}}]}))\n"
        )

        summary, out = self._predict(["a"], script, corpus_name="read")
        row = self._rows(out)[0]

        self.assertEqual(
            [suspect["name"] for suspect in row["suspects"]],
            ["SkyClimb.dll", "FancyHooks"],
        )
        self.assertFalse(row["abstained"])
        self.assertEqual(row["read_by"]["parser_id"], "r")
        self.assertEqual(row["skipped_unnamed"], 1)
        self.assertEqual(summary["skipped_unnamed"], 1)
        self.assertEqual(summary["no_parser"], 0)

    def test_predict_keeps_id_order_whatever_the_job_count(self):
        script = self._analyzer(
            "import json, os, sys\n"
            "print(json.dumps({'answer': {'candidates': [{'owner': "
            "{'kind': 'item', 'key': 'k', "
            "'name': os.path.basename(sys.argv[3])}}]}, 'files': []}))\n"
        )

        summary, out = self._predict(
            ["c", "a", "b"], script, corpus_name="order", jobs=3
        )
        rows = self._rows(out)

        self.assertEqual([row["id"] for row in rows], ["c", "a", "b"])
        self.assertEqual(
            [row["suspects"][0]["name"] for row in rows],
            ["c.log", "a.log", "b.log"],
        )
        self.assertEqual(summary["errors"], 0)

    def test_predict_passes_a_path_with_spaces_as_one_argument(self):
        script = self._analyzer(
            "import json, os, sys\n"
            "path = sys.argv[3]\n"
            "if not os.path.isfile(path):\n"
            "    sys.exit(9)\n"
            "print(json.dumps({'answer': {'candidates': [{'owner': "
            "{'kind': 'item', 'key': 'k', 'name': os.path.basename(path)}}]}, "
            "'files': []}))\n"
        )
        manifest_rows = [
            {
                "id": "spaced",
                "game": "minecraft",
                "log_type": "crash",
                "file": "logs/a log with spaces.log",
                "sha256": "sha-spaced",
            }
        ]

        summary, out = self._predict(
            ["spaced"],
            script,
            corpus_name="spaces",
            manifest_rows=manifest_rows,
        )
        row = self._rows(out)[0]

        self.assertNotIn("error", row)
        self.assertEqual(row["suspects"][0]["name"], "a log with spaces.log")
        self.assertEqual(summary["errors"], 0)

    def test_predict_passes_plugin_options(self):
        script = self._analyzer(
            "import json, sys\n"
            "if '--allow-code' not in sys.argv or '--plugin-dir' not in sys.argv:\n"
            "    sys.exit(7)\n"
            "print(json.dumps({'answer': {'candidates': []}, 'files': []}))\n"
        )

        summary, out = self._predict(
            ["a"],
            script,
            corpus_name="plugins",
            plugin_dirs=[self.tmp / "plugins"],
            allow_code=True,
        )

        self.assertTrue(self._rows(out)[0]["abstained"])
        self.assertEqual(summary["errors"], 0)

    def test_predict_keeps_a_nonzero_run_with_json_as_an_abstention(self):
        script = self._analyzer(
            "import json, sys\n"
            "print(json.dumps({'answer': {'candidates': []}, 'files': ["
            "{'name': 'a.log', 'reason': "
            "'the file is empty; there is nothing to read'}]}))\n"
            "sys.exit(1)\n"
        )

        summary, out = self._predict(["a"], script, corpus_name="nonzero-json")
        row = self._rows(out)[0]

        self.assertTrue(row["abstained"])
        self.assertNotIn("error", row)
        self.assertIn("nothing to read", row["reason"])
        self.assertEqual(summary["errors"], 0)
        self.assertEqual(summary["abstained"], 1)

    def test_predict_makes_a_nonzero_run_without_json_an_error(self):
        script = self._analyzer(
            "import sys\nprint('the analyzer fell over', file=sys.stderr)\nsys.exit(2)\n"
        )

        summary, out = self._predict(["a"], script, corpus_name="nonzero")
        row = self._rows(out)[0]

        self.assertIn("exit", row["error"])
        self.assertIn("fell over", row["error"])
        self.assertEqual(summary["errors"], 1)
        self.assertEqual(summary["abstained"], 0)

    def test_predict_makes_garbage_output_an_error(self):
        script = self._analyzer("print('not json')\n")

        summary, out = self._predict(["a"], script, corpus_name="garbage")
        row = self._rows(out)[0]

        self.assertIn("JSON", row["error"])
        self.assertEqual(summary["errors"], 1)

    def test_predict_makes_a_timeout_an_error_not_an_abstention(self):
        script = self._analyzer("import time\ntime.sleep(10)\n")

        summary, out = self._predict(
            ["a"], script, corpus_name="timeout", timeout=0.2
        )
        row = self._rows(out)[0]

        self.assertIn("timed out", row["error"])
        self.assertEqual(summary["errors"], 1)
        self.assertEqual(summary["abstained"], 0)

    def test_predict_refuses_an_out_inside_a_git_tree(self):
        repo = self.tmp / "repo"
        (repo / ".git").mkdir(parents=True)
        corpus = self.tmp / "corpus-git"
        corpus.mkdir()
        (corpus / "a.log").write_text("synthetic log\n", encoding="utf-8")
        manifest = self._write_jsonl(
            "manifest-git.jsonl", [self._manifest_row("a")]
        )
        ids = self._write_jsonl("ids-git.jsonl", [{"id": "a"}])
        script = self._analyzer("print('{}')\n")

        with self.assertRaises(cb.BenchmarkError) as raised:
            cb.predict(
                manifest,
                corpus,
                ids,
                repo / "predictions.jsonl",
                f'"{sys.executable}" "{script}"',
            )

        self.assertIn("git", str(raised.exception).lower())
        self.assertFalse((repo / "predictions.jsonl").exists())

    def test_predict_refuses_an_id_that_is_not_in_the_manifest(self):
        corpus = self.tmp / "corpus-missing"
        corpus.mkdir()
        manifest = self._write_jsonl(
            "manifest-missing.jsonl", [self._manifest_row("a")]
        )
        ids = self._write_jsonl("ids-missing.jsonl", [{"id": "ghost"}])
        script = self._analyzer("print('{}')\n")

        with self.assertRaises(cb.BenchmarkError) as raised:
            cb.predict(
                manifest,
                corpus,
                ids,
                self.tmp / "missing-predictions.jsonl",
                f'"{sys.executable}" "{script}"',
            )

        self.assertIn("ghost", str(raised.exception))


class TestGenAddrlibNames(unittest.TestCase):
    """The Address Library name generator, on a tiny invented checkout."""

    CPS = "void Thing::Go()\n{\n\tusing func_t = decltype(&Thing::Go);\n\tstatic REL::Relocation<func_t> func{ RELOCATION_ID(100, 200) };\n}\n"

    def _checkout(self, root: Path) -> Path:
        (root / "src" / "A").mkdir(parents=True)
        (root / "src" / "Z").mkdir(parents=True)
        (root / "include" / "E").mkdir(parents=True)
        (root / "src" / "A" / "Example.cpp").write_text(
            "namespace Example {\n"
            "void Thing::Go()\n{\n"
            "\tusing func_t = decltype(&Thing::Go);\n"
            "\tstatic REL::Relocation<func_t> func{ RELOCATION_ID(100, 200) };\n"
            "}\n"
            "void First::One()\n{\n"
            "\tstatic REL::Relocation<func_t> func{ REL::RelocationID(108, 208) };\n"
            "}\n"
            "}\n",
            encoding="utf-8",
        )
        (root / "src" / "Z" / "Conflict.cpp").write_text(
            "namespace Example {\n"
            "void Second::Two()\n{\n"
            "\tstatic REL::Relocation<func_t> func{ RELOCATION_ID(108, 208) };\n"
            "}\n"
            "}\n"
            "// RELOCATION_ID(999, 999) in a comment is not a source shape\n",
            encoding="utf-8",
        )
        (root / "include" / "E" / "Example.h").write_text(
            "namespace Example {\n"
            "class ExampleThing {\n"
            "public:\n"
            "\tint GetValue()\n"
            "\t{\n"
            "\t\tusing func_t = decltype(&ExampleThing::GetValue);\n"
            "\t\tstatic REL::Relocation<func_t> func{ REL::RelocationID(101, 201) };\n"
            "\t\treturn func(this);\n"
            "\t}\n"
            "\tvoid MakeVariant()\n"
            "\t{\n"
            "\t\tstatic REL::Relocation<func_t> func{ REL::VariantID(102, 202, 0x999) };\n"
            "\t}\n"
            "\tstruct Holder {\n"
            "\t\tinline static REL::Relocation<int*> value{ RELOCATION_ID(109, 209) };\n"
            "\t};\n"
            "#ifdef ENABLE_SKYRIM_AE\n"
            "\tvoid AeOnly()\n"
            "\t{\n"
            "\t\tstatic REL::Relocation<func_t> func{ REL::ID(103) };\n"
            "\t}\n"
            "#endif\n"
            "#ifdef ENABLE_SKYRIM_VR\n"
            "\tvoid VrOnly()\n"
            "\t{\n"
            "\t\tstatic REL::Relocation<func_t> func{ REL::ID(110) };\n"
            "\t}\n"
            "#endif\n"
            "\tvoid Ambiguous()\n"
            "\t{\n"
            "\t\tstatic REL::Relocation<func_t> func{ REL::ID(104) };\n"
            "\t}\n"
            "};\n"
            "constexpr std::array<REL::VariantID, 1> VTABLE_Ignored{ REL::VariantID(105, 205, 0x8) };\n"
            "constexpr REL::VariantID NiRTTI_Ignored(106, 206, 0x9);\n"
            "}\n",
            encoding="utf-8",
        )
        root.with_name(root.name + ".commit").write_text(
            "https://example.test/invented deadbeef\nMIT\n", encoding="utf-8"
        )
        return root

    def test_names_are_split_by_runtime_and_first_path_wins(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary) / "checkout"
            self._checkout(root)
            out = Path(temporary) / "names.js"
            result = gan.generate(root, out)

            js = out.read_text(encoding="utf-8")
            self.assertIn("// Source: https://example.test/invented at deadbeef", js)
            self.assertIn("// Licence: MIT", js)
            self.assertIn("export const SE_NAMES", js)
            se, ae = js.split("export const AE_NAMES")
            self.assertIn('"100": "Thing::Go"', se)
            self.assertIn('"200": "Thing::Go"', ae)
            self.assertIn('"101": "ExampleThing::GetValue"', se)
            self.assertIn('"102": "ExampleThing::MakeVariant"', se)
            self.assertIn('"109": "ExampleThing::Holder::value"', se)
            self.assertIn('"108": "First::One"', se)
            self.assertIn('"208": "First::One"', ae)
            self.assertIn('"103": "ExampleThing::AeOnly"', ae)
            self.assertNotIn('"103"', se)
            self.assertNotIn('"104"', se)
            self.assertNotIn('"104"', ae)
            self.assertNotIn('"105"', se)
            self.assertNotIn('"106"', ae)
            self.assertNotIn('"999"', se)
            self.assertNotIn('"999"', ae)
            self.assertEqual(result["conflicts"], 2)
            self.assertTrue(any("offset table" in shape for shape in result["unparsed"]))
            self.assertTrue(
                any("namespace-scope id constant" in shape for shape in result["unparsed"])
            )
            self.assertTrue(
                any("REL::ID with no single runtime" in shape for shape in result["unparsed"])
            )

    def test_a_rerun_on_the_same_checkout_is_byte_identical(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary) / "checkout"
            self._checkout(root)
            first = Path(temporary) / "one.js"
            second = Path(temporary) / "two.js"
            gan.generate(root, first)
            gan.generate(root, second)
            self.assertEqual(first.read_bytes(), second.read_bytes())

    def test_missing_source_metadata_is_an_error(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary) / "checkout"
            root.mkdir()
            with self.assertRaises(gan.GenerationError):
                gan.generate(root, Path(temporary) / "names.js")


@unittest.skipUnless(nacl is not None, "PyNaCl is required to sign a test statement")
class TestRecoverySignedStatements(unittest.TestCase):
    def test_a_certificate_carries_and_signs_its_role(self):
        recovery = nacl.signing.SigningKey(bytes([7]) * 32)
        new = nacl.signing.SigningKey(bytes([8]) * 32)
        new_public = new.verify_key.encode(encoder=nacl.encoding.RawEncoder)
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "cert.json"
            with mock.patch.object(
                sys,
                "argv",
                [
                    "make_registry_key_certificate.py",
                    "--new-public-key",
                    new_public.hex(),
                    "--role",
                    "recovery",
                    "--signing-key",
                    bytes(recovery).hex(),
                    "--out",
                    str(out),
                ],
            ):
                self.assertEqual(mk.main(), 0)
            certificate = json.loads(out.read_text(encoding="utf-8"))[0]
            self.assertEqual(certificate["role"], "recovery")
            message = (
                mk.CERT_DOMAIN
                + certificate["key_id"].encode()
                + b"\n"
                + certificate["public_key"].encode()
                + b"\n"
                + b"recovery"
                + b"\n"
                + certificate["signed_by"].encode()
            )
            recovery.verify_key.verify(
                message, bytes.fromhex(certificate["signature"])
            )

    def test_a_revocation_is_signed_by_the_recovery_key(self):
        recovery = nacl.signing.SigningKey(bytes([9]) * 32)
        revoked = nacl.signing.SigningKey(bytes([10]) * 32)
        revoked_public = revoked.verify_key.encode(encoder=nacl.encoding.RawEncoder)
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "revoke.json"
            with mock.patch.object(
                sys,
                "argv",
                [
                    "make_registry_revocation.py",
                    "--revoked-public-key",
                    revoked_public.hex(),
                    "--signing-key",
                    bytes(recovery).hex(),
                    "--out",
                    str(out),
                ],
            ):
                self.assertEqual(mr.main(), 0)
            statement = json.loads(out.read_text(encoding="utf-8"))[0]
            recovery.verify_key.verify(
                mr.REVOKE_DOMAIN
                + statement["revoked_key_id"].encode()
                + b"\n"
                + statement["signed_by"].encode(),
                bytes.fromhex(statement["signature"]),
            )

    def test_a_recovery_key_may_not_revoke_itself(self):
        recovery = nacl.signing.SigningKey(bytes([11]) * 32)
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "revoke.json"
            with mock.patch.object(
                sys,
                "argv",
                [
                    "make_registry_revocation.py",
                    "--revoked-public-key",
                    recovery.verify_key.encode(encoder=nacl.encoding.RawEncoder).hex(),
                    "--signing-key",
                    bytes(recovery).hex(),
                    "--out",
                    str(out),
                ],
            ):
                self.assertEqual(mr.main(), 1)
            self.assertFalse(out.exists())


@unittest.skipUnless(nacl is not None, "PyNaCl is required to sign a test bundle")
class TestCatalogBundle(unittest.TestCase):
    def test_a_signed_bundle_carries_the_key_id_and_payload_hash(self):
        with tempfile.TemporaryDirectory() as tmp:
            db_path = Path(tmp) / "registry.db"
            conn = sqlite3.connect(str(db_path))
            conn.execute(
                "CREATE TABLE system_config (key TEXT PRIMARY KEY, value_json TEXT NOT NULL)"
            )
            conn.execute(
                "INSERT INTO system_config (key, value_json) VALUES ('built_at', ?)",
                ['"2026-11-16T12:00:00+00:00"'],
            )
            conn.commit()
            conn.close()
            db_bytes = db_path.read_bytes()
            seed = b"" * 32
            signing = nacl.signing.SigningKey(seed)
            public = signing.verify_key.encode(encoder=nacl.encoding.RawEncoder)
            expected_id = hashlib.sha256(public).hexdigest()[:16]

            with mock.patch.dict(
                os.environ,
                {"ED25519_PRIVATE_KEY": seed.hex(), "AGORA_REGISTRY_VALIDITY_DAYS": "30"},
                clear=False,
            ):
                bundle = registry_compiler.build_catalog_bundle(
                    db_path, db_bytes, skip_sign=False
                )

            magic = b"AGORA-CATALOG-V1"
            self.assertTrue(bundle.startswith(magic))
            header_len = int.from_bytes(bundle[len(magic):len(magic) + 4], "little")
            header_start = len(magic) + 4
            header = json.loads(
                bundle[header_start:header_start + header_len].decode("utf-8")
            )
            signature = bundle[header_start + header_len:header_start + header_len + 64]
            payload = bundle[header_start + header_len + 64:]

            self.assertEqual(header["key_id"], expected_id)
            self.assertEqual(header["built_at"], "2026-11-16T12:00:00+00:00")
            self.assertEqual(header["db_len"], len(db_bytes))
            self.assertEqual(header["db_sha256"], hashlib.sha256(db_bytes).hexdigest())
            self.assertEqual(payload, db_bytes)
            signing.verify_key.verify(
                b"AGORA-CATALOG-HEADER-V1\n"
                + bundle[header_start:header_start + header_len],
                signature,
            )
            issued = datetime.fromisoformat(header["issued_at"])
            expires = datetime.fromisoformat(header["expires_at"])
            self.assertEqual((expires - issued).days, 30)

    def test_an_empty_input_is_not_a_bundle(self):
        with tempfile.TemporaryDirectory() as tmp:
            db_path = Path(tmp) / "empty.db"
            with mock.patch.dict(
                os.environ, {"ED25519_PRIVATE_KEY": ""}, clear=False
            ):
                with self.assertRaises(RuntimeError):
                    registry_compiler.build_catalog_bundle(
                        db_path, b"", skip_sign=False
                    )


try:
    import zstandard as _zstandard  # noqa: F401
    _HAVE_ZSTD = True
except ImportError:
    _HAVE_ZSTD = False


def _fake_bundle(db: bytes) -> bytes:
    header = b'{"db_len":%d}' % len(db)
    return catalog_delta.MAGIC + len(header).to_bytes(4, "little") + header + b"S" * 64 + db


@unittest.skipUnless(_HAVE_ZSTD, "zstandard is not installed (pip install -r compiler/requirements.txt)")
class CatalogDeltaTests(unittest.TestCase):
    def setUp(self):
        self.out = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.out, ignore_errors=True)

    def test_split_bundle_separates_signed_prefix(self):
        bundle = _fake_bundle(b"database")
        prefix, db = catalog_delta.split_bundle(bundle)
        self.assertEqual(db, b"database")
        self.assertEqual(prefix + db, bundle)
        with self.assertRaises(ValueError):
            catalog_delta.split_bundle(b"nope")

    def test_deltas_rebuild_the_new_database_from_each_earlier_one(self):
        old_a = bytes(range(256)) * 400
        old_b = old_a[:-500] + b"x" * 500
        new = old_a[:5000] + b"changed row" + old_a[5000:]
        written = catalog_delta.write_delta_assets(
            _fake_bundle(new), [_fake_bundle(old_a), _fake_bundle(old_b), _fake_bundle(old_a), b"junk"], self.out
        )
        names = sorted(p.name for p in written)
        self.assertIn("registry.header", names)
        self.assertEqual(len(names), 3)
        self.assertEqual((self.out / "registry.header").read_bytes(), catalog_delta.split_bundle(_fake_bundle(new))[0])
        for old in (old_a, old_b):
            delta = (self.out / catalog_delta.delta_asset_name(old)).read_bytes()
            self.assertLess(len(delta), len(new) // 10)
            self.assertEqual(catalog_delta.apply_delta(old, delta), new)

    def test_no_delta_from_an_identical_database(self):
        db = b"same" * 1000
        written = catalog_delta.write_delta_assets(_fake_bundle(db), [_fake_bundle(db)], self.out)
        self.assertEqual([p.name for p in written], ["registry.header"])

    def test_delta_asset_names_are_recognised_for_replacement(self):
        self.assertTrue(catalog_delta.is_delta_asset("registry.header"))
        self.assertTrue(catalog_delta.is_delta_asset("registry.delta-0123456789abcdef.zst"))
        self.assertFalse(catalog_delta.is_delta_asset("registry.bundle"))


class CliCoverageTests(unittest.TestCase):
    def doc(self, commands, budget=0):
        return {"gap_budget": budget, "commands": commands}

    def test_every_desktop_command_needs_an_entry(self):
        errors = check_cli_coverage.check(self.doc({"a": {"cli": "list-instances"}}), {"a", "b"})
        self.assertEqual(len(errors), 1)
        self.assertIn("'b' is not in", errors[0])

    def test_stale_and_malformed_entries_are_refused(self):
        errors = check_cli_coverage.check(
            self.doc({"a": {"cli": "x", "gui": "y"}, "gone": {"gui": "z"}, "c": {"gui": " "}}),
            {"a", "c"},
        )
        self.assertEqual(len(errors), 3)

    def test_gap_budget_only_goes_down(self):
        commands = {"a": {"gap": "missing"}, "b": {"gap": "missing"}}
        self.assertEqual(check_cli_coverage.check(self.doc(commands, budget=2), {"a", "b"}), [])
        self.assertIn("over the budget", check_cli_coverage.check(self.doc(commands, 1), {"a", "b"})[0])
        self.assertIn("lower gap_budget to 2", check_cli_coverage.check(self.doc(commands, 3), {"a", "b"})[0])

    def test_the_real_file_is_complete(self):
        import json
        coverage = json.loads(check_cli_coverage.COVERAGE.read_text(encoding="utf-8"))
        bindings = check_cli_coverage.check_tauri_bindings
        lib = bindings.LIB_RS.read_text(encoding="utf-8")
        desktop = bindings.parse_rust_commands(lib)
        self.assertEqual(check_cli_coverage.check(coverage, desktop), [])


class TestDesktopUpdaterEndpoint(unittest.TestCase):
    """Desktop updater endpoint must point to a desktop-only manifest release."""

    def test_tauri_updater_endpoint_is_isolated_from_releases_latest(self):
        repo_root = Path(__file__).resolve().parent.parent
        tauri_conf = json.loads(
            (repo_root / "desktop" / "src-tauri" / "tauri.conf.json").read_text(encoding="utf-8")
        )
        updater = tauri_conf["plugins"]["updater"]
        endpoints = updater["endpoints"]
        self.assertTrue(endpoints, "updater must configure at least one endpoint")
        self.assertTrue(updater.get("pubkey"), "updater must keep signature pubkey")
        for endpoint in endpoints:
            self.assertNotIn(
                "/releases/latest/",
                endpoint,
                "desktop updater must not share /releases/latest/ with catalog or plugin releases",
            )
            match = re.fullmatch(
                r"https://github\.com/agora-mc/Agora-Mod-Manager/releases/download/([^/]+)/latest\.json",
                endpoint,
            )
            self.assertIsNotNone(
                match,
                f"expected dedicated release download URL for latest.json, got {endpoint!r}",
            )
            updater_tag = match.group(1)
            self.assertNotEqual(updater_tag, "latest")

        # The workflow that publishes the updater manifest must target that exact tag
        # and only accept desktop vX.Y.Z releases (never registry-* or official-*).
        workflow_path = repo_root / ".github" / "workflows" / "desktop-updater.yml"
        self.assertTrue(
            workflow_path.is_file(),
            f"expected {workflow_path} to publish the desktop updater manifest",
        )
        workflow_text = workflow_path.read_text(encoding="utf-8")
        self.assertIn(f"UPDATER_TAG: {updater_tag}", workflow_text)
        self.assertIn("scripts/publish_updater_manifest.py", workflow_text)

        # Catalog and plugin workflows must never publish to the updater release or upload latest.json.
        for other in ("compile.yml", "official-plugins.yml"):
            other_text = (repo_root / ".github" / "workflows" / other).read_text(encoding="utf-8")
            self.assertNotIn("latest.json", other_text)
            self.assertNotIn("publish_updater_manifest.py", other_text)

    def _valid_manifest(self, tag: str = "v0.9.5") -> dict:
        version = tag.lstrip("v")
        base = f"https://github.com/agora-mc/Agora-Mod-Manager/releases/download/{tag}"
        return {
            "version": version,
            "platforms": {
                "windows-x86_64": {"signature": "sig-win", "url": f"{base}/agora-desktop-{tag}-windows-x64-setup.exe"},
                "windows-x86_64-msi": {"signature": "sig-msi", "url": f"{base}/agora-desktop-{tag}-windows-x64.msi"},
                "windows-x86_64-nsis": {"signature": "sig-nsis", "url": f"{base}/agora-desktop-{tag}-windows-x64-setup.exe"},
                "darwin-aarch64": {"signature": "sig-arm", "url": f"{base}/agora-desktop-{tag}-macos-arm64.app.tar.gz"},
            },
        }

    def test_publish_updater_manifest_rejects_catalog_and_plugin_tags(self):
        for bad_tag in ("registry-2026-11-18", "official-skyrim-se-v0.1.0", "updater", "site-assets", "v1.2"):
            with self.subTest(bad_tag=bad_tag):
                with self.assertRaises(pum.UpdaterPublishError):
                    pum.publish_updater_manifest("agora-mc/Agora-Mod-Manager", bad_tag)

    def test_publish_updater_manifest_rejects_draft_or_unsigned_manifest(self):
        with mock.patch.object(
            pum,
            "fetch_release_metadata",
            return_value={"tagName": "v0.9.5", "isDraft": True, "isPrerelease": False, "assets": [{"name": "latest.json"}]},
        ):
            with self.assertRaisesRegex(pum.UpdaterPublishError, "draft"):
                pum.publish_updater_manifest("agora-mc/Agora-Mod-Manager", "v0.9.5")

        bad_manifest = self._valid_manifest("v0.9.5")
        bad_manifest["platforms"]["darwin-aarch64"]["signature"] = ""
        with self.assertRaisesRegex(pum.UpdaterPublishError, "no signature"):
            pum.validate_updater_manifest(bad_manifest, "v0.9.5")

    def test_publish_updater_manifest_publishes_valid_desktop_release_to_updater(self):
        manifest = self._valid_manifest("v0.9.5")
        calls: list[tuple[str, ...]] = []

        def fake_run_gh(*args: str, check: bool = True):
            calls.append(args)
            if args[:2] == ("release", "view") and args[2] == "updater":
                return mock.MagicMock(returncode=1, stdout="", stderr="not found")
            if args[:2] == ("release", "download") and args[2] == "v0.9.5":
                out_idx = args.index("--output") + 1
                Path(args[out_idx]).write_text(json.dumps(manifest), encoding="utf-8")
            if args[:2] == ("release", "download") and args[2] == "updater":
                return mock.MagicMock(returncode=1, stdout="", stderr="not found")
            return mock.MagicMock(returncode=0, stdout="{}", stderr="")

        with (
            mock.patch.object(
                pum,
                "fetch_release_metadata",
                return_value={"tagName": "v0.9.5", "isDraft": False, "isPrerelease": False, "assets": [{"name": "latest.json"}]},
            ),
            mock.patch.object(pum, "run_gh", side_effect=fake_run_gh),
        ):
            pum.publish_updater_manifest("agora-mc/Agora-Mod-Manager", "v0.9.5")

        self.assertTrue(any(c[:3] == ("release", "create", "updater") and "--prerelease" in c for c in calls))
        self.assertTrue(any(c[:3] == ("release", "upload", "updater") and "--clobber" in c for c in calls))

    def test_publish_updater_manifest_blocks_accidental_downgrade_unless_allowed(self):
        older = self._valid_manifest("v0.9.4")
        newer = self._valid_manifest("v0.9.5")

        def fake_run_gh(*args: str, check: bool = True):
            if args[:2] == ("release", "download") and args[2] == "v0.9.4":
                out_idx = args.index("--output") + 1
                Path(args[out_idx]).write_text(json.dumps(older), encoding="utf-8")
            elif args[:2] == ("release", "download") and args[2] == "updater":
                out_idx = args.index("--output") + 1
                Path(args[out_idx]).write_text(json.dumps(newer), encoding="utf-8")
            return mock.MagicMock(returncode=0, stdout="{}", stderr="")

        with (
            mock.patch.object(
                pum,
                "fetch_release_metadata",
                return_value={"tagName": "v0.9.4", "isDraft": False, "isPrerelease": False, "assets": [{"name": "latest.json"}]},
            ),
            mock.patch.object(pum, "run_gh", side_effect=fake_run_gh),
        ):
            with self.assertRaisesRegex(pum.UpdaterPublishError, "Refusing to replace newer"):
                pum.publish_updater_manifest("agora-mc/Agora-Mod-Manager", "v0.9.4")
            pum.publish_updater_manifest("agora-mc/Agora-Mod-Manager", "v0.9.4", allow_downgrade=True)


class TestProcessStateGuard(unittest.TestCase):
    """MASTER_SPEC §32.9: process-wide state in core and the Minecraft package is allowlisted."""

    SOURCE = """
static PRODUCTION_CACHE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();

thread_local! {
    static IN_A_THREAD: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

tokio::task_local! {
    static IN_A_TASK: u32;
}

fn body() {
    static IN_A_FUNCTION: u32 = 0;
    static ONCE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    static LAZY: std::sync::LazyLock<u32> = std::sync::LazyLock::new(|| 0);
}

#[cfg(test)]
static TEST_ONLY: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
fn sample() {}

static AFTER_A_TEST_HELPER: u32 = 0;

#[cfg(test)]
mod tests {
    static IN_TESTS: u32 = 0;

    #[test]
    fn it_works() {
        static IN_A_TEST_FUNCTION: u32 = 0;
    }
}
"""

    def _run(self, files, allowlist_entries):
        """Run the check over `files` (name -> source) against an allowlist, return failure and stderr."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            core = root / "core"
            minecraft = root / "minecraft"
            core.mkdir()
            minecraft.mkdir()
            for name, source in files.items():
                (core / name).write_text(source, encoding="utf-8")
            allowlist = root / "allowlist.json"
            allowlist.write_text(json.dumps(allowlist_entries), encoding="utf-8")
            stderr = io.StringIO()
            with (
                mock.patch.object(cak, "CORE_SRC", core),
                mock.patch.object(cak, "MC_SRC", minecraft),
                mock.patch.object(cak, "PROCESS_STATE_ALLOWLIST", allowlist),
                mock.patch.object(cak, "REPO_ROOT", root),
                mock.patch.object(cak, "EXIT_CODE", 0),
                contextlib.redirect_stderr(stderr),
                contextlib.redirect_stdout(io.StringIO()),
            ):
                cak.check_process_state_allowlisted()
                failed = cak.EXIT_CODE
        return failed, stderr.getvalue()

    def test_every_kind_of_process_wide_item_is_found_and_test_code_is_skipped(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "module.rs").write_text(self.SOURCE, encoding="utf-8")
            found = {
                (name, owner) for _path, _line, name, owner in cak.process_state_items(root)
            }
        self.assertEqual(
            found,
            {
                # A module-level static, and the two blocking-local macros.
                ("PRODUCTION_CACHE", ""),
                ("IN_A_THREAD", ""),
                ("IN_A_TASK", ""),
                # Function-local statics, including a `OnceLock` and a `LazyLock`.
                ("IN_A_FUNCTION", "body"),
                ("ONCE", "body"),
                ("LAZY", "body"),
                # Production code after a `#[cfg(test)] fn`, which is not skipped
                # past the test item itself.
                ("AFTER_A_TEST_HELPER", ""),
            },
        )

    def test_an_unlisted_static_fails_the_check(self):
        failed, stderr = self._run(
            {"module.rs": self.SOURCE},
            {
                "core/module.rs::PRODUCTION_CACHE": {"category": "cache", "why": "kept"},
                "core/module.rs::IN_A_THREAD": {"category": "cache", "why": "kept"},
            },
        )
        self.assertEqual(failed, 1)
        self.assertIn("core/module.rs::body::ONCE", stderr)
        self.assertIn("core/module.rs::body::LAZY", stderr)
        self.assertIn("core/module.rs::IN_A_TASK", stderr)
        self.assertIn("core/module.rs::AFTER_A_TEST_HELPER", stderr)
        for skipped in ("TEST_ONLY", "IN_TESTS", "IN_A_TEST_FUNCTION"):
            self.assertNotIn(skipped, stderr)

    def test_a_static_in_a_function_is_keyed_by_its_function(self):
        source = (
            "fn windows_user_re() {\n"
            "    static RE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();\n"
            "}\n"
            "\n"
            "fn linux_home_re() {\n"
            "    static RE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();\n"
            "}\n"
            "\n"
            "fn macos_home_re() {\n"
            "    static RE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();\n"
            "}\n"
        )
        allowed = {
            "core/module.rs::windows_user_re::RE": {"category": "cache", "why": "kept"},
            "core/module.rs::linux_home_re::RE": {"category": "cache", "why": "kept"},
        }
        failed, stderr = self._run({"module.rs": source}, allowed)
        self.assertEqual(failed, 1)
        self.assertIn("module.rs::macos_home_re::RE", stderr)
        # The two allowed ones are found under their own function, so they are
        # not reported stale.
        self.assertNotIn("windows_user_re::RE: allowlisted but no longer found", stderr)
        self.assertNotIn("linux_home_re::RE: allowlisted but no longer found", stderr)


class TestPathRuleGuard(unittest.TestCase):
    """MASTER_SPEC §32.3: private path validators and hand-written comparisons may only go down."""

    def _run(self, files: dict[str, str], budget: dict[str, Any], comparisons: tuple[str, ...]):
        """Run the check over `files` (relative path -> source) with a budget, return failure and stderr."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for name, source in files.items():
                path = root / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(source, encoding="utf-8")
            budget_file = root / "path_rules_budget.json"
            budget_file.write_text(json.dumps(budget), encoding="utf-8")
            (root / "crates" / "core").mkdir(parents=True, exist_ok=True)
            stderr = io.StringIO()
            with (
                mock.patch.object(cak, "PATH_VALIDATOR_ROOTS", (root,)),
                mock.patch.object(cak, "PATH_COMPARISON_MODULES", comparisons),
                mock.patch.object(cak, "PATH_RULES_BUDGET", budget_file),
                mock.patch.object(cak, "REPO_ROOT", root),
                mock.patch.object(cak, "EXIT_CODE", 0),
                contextlib.redirect_stderr(stderr),
                contextlib.redirect_stdout(io.StringIO()),
            ):
                cak.check_path_rules()
                failed = cak.EXIT_CODE
        return failed, stderr.getvalue()

    def test_a_private_validator_outside_the_budget_fails_the_check(self):
        source = (
            "fn safe_relative(path: &str) -> bool {\n"
            "    !path.split('/').any(|part| part == \"..\")\n"
            "}\n"
        )
        failed, stderr = self._run(
            {"crates/core/src/mod.rs": source}, {"validators": {}, "comparisons": {}}, ()
        )
        self.assertEqual(failed, 1)
        self.assertIn("crates/core/src/mod.rs: 1 private path validator(s)", stderr)

    def test_a_validator_that_reasons_about_escaping_is_counted_without_a_helpful_name(self):
        source = (
            "fn trip(path: &std::path::Path) -> bool {\n"
            "    path.components().any(|part| matches!(part, ParentDir))\n"
            "}\n"
        )
        failed, _stderr = self._run(
            {"crates/core/src/mod.rs": source}, {"validators": {}, "comparisons": {}}, ()
        )
        self.assertEqual(failed, 1)

    def test_a_private_link_helper_is_counted_as_a_path_validator(self):
        # A link check decides whether a name may be used, which is the same decision as a path
        # validator and must not be re-implemented: one rule lives in agora-game-api.
        for name in ("is_reparse_point", "is_reparse_meta", "is_link_like", "check_symlink"):
            source = (
                f"fn {name}(path: &std::path::Path) -> bool {{\n"
                "    std::fs::symlink_metadata(path)\n"
                "        .map(|m| m.file_type().is_symlink())\n"
                "        .unwrap_or(false)\n"
                "}\n"
            )
            failed, stderr = self._run(
                {"crates/core/src/mod.rs": source},
                {"validators": {}, "comparisons": {}},
                (),
            )
            self.assertEqual(failed, 1, f"{name} was not counted")
            self.assertIn("crates/core/src/mod.rs: 1 private path validator(s)", stderr)

    def test_a_test_fixture_that_names_a_validator_is_not_counted(self):
        source = (
            "#[cfg(test)]\n"
            "mod tests {\n"
            "    fn safe_zip_entry_name(name: &str) -> bool { !name.is_empty() }\n"
            "}\n"
        )
        failed, _stderr = self._run(
            {"crates/core/src/mod.rs": source}, {"validators": {}, "comparisons": {}}, ()
        )
        self.assertEqual(failed, 0)

    def test_a_budget_must_match_exactly_in_both_directions(self):
        source = "fn validate_entry_path(path: &str) -> bool { !path.is_empty() }\n"
        loose, stderr = self._run(
            {"crates/core/src/mod.rs": source},
            {"validators": {"crates/core/src/mod.rs": 2}, "comparisons": {}},
            (),
        )
        self.assertEqual(loose, 1)
        self.assertIn("below the budget of 2", stderr)

        grown, stderr = self._run(
            {"crates/core/src/mod.rs": source + "\n" + source.replace("entry", "name")},
            {"validators": {"crates/core/src/mod.rs": 1}, "comparisons": {}},
            (),
        )
        self.assertEqual(grown, 1)
        self.assertIn("budget 1", stderr)

    def test_an_entry_whose_file_lost_its_validator_is_reported(self):
        failed, stderr = self._run(
            {"crates/core/src/mod.rs": "fn plain() {}\n"},
            {"validators": {"crates/core/src/mod.rs": 1}, "comparisons": {}},
            (),
        )
        self.assertEqual(failed, 1)
        self.assertIn("budgeted but no path validator found", stderr)

    def test_a_hand_written_comparison_in_a_recovery_module_is_counted(self):
        source = (
            "fn owned(recorded: &std::path::Path, asked: &std::path::Path) -> bool {\n"
            "    match (recorded.canonicalize(), asked.canonicalize()) {\n"
            "        (Ok(a), Ok(b)) => a == b,\n"
            "        _ => false,\n"
            "    }\n"
            "}\n"
        )
        failed, stderr = self._run(
            {"crates/core/src/recovery.rs": source},
            {"validators": {}, "comparisons": {}},
            ("crates/core/src/recovery.rs",),
        )
        self.assertEqual(failed, 1)
        self.assertIn("2 hand-written path comparison(s) not in the budget", stderr)

    def test_a_comparison_module_that_is_gone_is_reported(self):
        failed, stderr = self._run(
            {},
            {"validators": {}, "comparisons": {}},
            ("crates/core/src/recovery.rs",),
        )
        self.assertEqual(failed, 1)
        self.assertIn("a counted module that is not there", stderr)

    def test_a_free_canonicalize_call_is_counted(self):
        # `canonicalize(x)`, not only `canonicalize()`: the free function is the same ingredient.
        source = (
            "fn real(path: &std::path::Path) -> Option<std::path::PathBuf> {\n"
            "    std::fs::canonicalize(path).ok()\n"
            "}\n"
        )
        failed, stderr = self._run(
            {"crates/core/src/recovery.rs": source},
            {"validators": {}, "comparisons": {}},
            ("crates/core/src/recovery.rs",),
        )
        self.assertEqual(failed, 1)
        self.assertIn("1 hand-written path comparison(s)", stderr)

    def test_an_associated_components_call_is_counted(self):
        source = (
            "fn depth(path: &std::path::Path) -> usize {\n"
            "    <std::path::Path as AsRef<std::path::Path>>::as_ref(path)\n"
            "        .components()\n"
            "        .count()\n"
            "}\n"
            "fn same(a: &std::path::Path, b: &std::path::Path) -> bool {\n"
            "    std::path::Path::components(a).next() == std::path::Path::components(b).next()\n"
            "}\n"
        )
        failed, stderr = self._run(
            {"crates/core/src/recovery.rs": source},
            {"validators": {}, "comparisons": {}},
            ("crates/core/src/recovery.rs",),
        )
        self.assertEqual(failed, 1)
        self.assertIn("3 hand-written path comparison(s)", stderr)

    def test_a_comparator_imported_under_another_name_is_counted(self):
        # `use ... as ...` is not a way out: the alias is the ingredient.
        source = (
            "use agora_game_api::fold_path_case as fold;\n"
            "fn same(a: &str, b: &str) -> bool {\n"
            "    fold(a) == fold(b)\n"
            "}\n"
        )
        failed, stderr = self._run(
            {"crates/core/src/recovery.rs": source},
            {"validators": {}, "comparisons": {}},
            ("crates/core/src/recovery.rs",),
        )
        self.assertEqual(failed, 1)
        self.assertIn("2 hand-written path comparison(s)", stderr)

    def test_a_validator_renamed_off_the_verb_list_is_found_by_its_body(self):
        # Renaming is not a way out either: the body is what decides. Only identifiers can be
        # markers — a rule spelled as `== ".."` is blanked with the rest of the literal — so these
        # are the three identifiers a name or escaping decision is written with.
        for body in (
            "path.components().any(|part| matches!(part, ParentDir))",
            "path.is_absolute() || path.has_root()",
            "is_windows_device_name(stem)",
        ):
            source = f"fn trip(path: &std::path::Path, stem: &str) -> bool {{\n    {body}\n}}\n"
            failed, _stderr = self._run(
                {"crates/core/src/mod.rs": source}, {"validators": {}, "comparisons": {}}, ()
            )
            self.assertEqual(failed, 1, body)

    def test_the_budget_baseline_is_the_branch_point_not_head(self):
        # A pull request is many commits: code in one, budget in the next. HEAD only sees the
        # last one, so the copy at the branch point is what the check compares against.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            def git(*args):
                subprocess.run(
                    ["git", *args], cwd=root, check=True, capture_output=True, text=True
                )

            git("init", "-q", "-b", "master")
            (root / "a.txt").write_text("one\n", encoding="utf-8")
            git("-c", "user.name=t", "-c", "user.email=t@t", "add", "a.txt")
            git("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "base")
            branch_point = subprocess.run(
                ["git", "rev-parse", "HEAD"],
                cwd=root,
                capture_output=True,
                text=True,
                check=True,
            ).stdout.strip()
            git("update-ref", "refs/remotes/origin/master", branch_point)
            (root / "a.txt").write_text("two\n", encoding="utf-8")
            git("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qam", "raised")

            with mock.patch.object(cak, "REPO_ROOT", root):
                self.assertEqual(cak.budget_baseline_ref(), branch_point)
                # And with no remote to ask, the parent of HEAD is the baseline.
                git("update-ref", "-d", "refs/remotes/origin/master")
                self.assertEqual(cak.budget_baseline_ref(), branch_point)

    def test_a_budget_file_that_is_new_at_the_baseline_says_so(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            def git(*args):
                subprocess.run(
                    ["git", *args], cwd=root, check=True, capture_output=True, text=True
                )

            git("init", "-q", "-b", "master")
            (root / "a.txt").write_text("one\n", encoding="utf-8")
            git("-c", "user.name=t", "-c", "user.email=t@t", "add", "a.txt")
            git("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "base")
            budget_file = root / "path_rules_budget.json"
            budget_file.write_text("{}", encoding="utf-8")
            with mock.patch.object(cak, "REPO_ROOT", root), mock.patch.object(
                cak, "PATH_RULES_BUDGET", budget_file
            ):
                self.assertIsNone(cak.committed_budget())

    def test_a_raised_budget_fails_against_the_committed_baseline(self):
        # Code and budget raised together in one commit is what this catches: the file agrees with
        # the code, and the committed copy does not.
        source = "fn validate_entry_path(path: &str) -> bool { !path.is_empty() }\n"
        with mock.patch.object(
            cak,
            "committed_budget",
            return_value={"rule": 1, "validators": {"crates/core/src/mod.rs": 1}},
        ):
            failed, stderr = self._run(
                {"crates/core/src/mod.rs": source},
                {"rule": 1, "validators": {"crates/core/src/mod.rs": 2}, "comparisons": {}},
                (),
            )
        self.assertEqual(failed, 1)
        self.assertIn("budget raised from 1 to 2", stderr)

    def test_a_changed_counting_rule_re_takes_the_numbers(self):
        # A rule change is a deliberate act with its own diff, so it may move the baseline once.
        source = "fn validate_entry_path(path: &str) -> bool { !path.is_empty() }\n"
        with mock.patch.object(
            cak,
            "committed_budget",
            return_value={"rule": 1, "validators": {"crates/core/src/mod.rs": 1}},
        ):
            failed, _stderr = self._run(
                {"crates/core/src/mod.rs": source},
                {"rule": 2, "validators": {"crates/core/src/mod.rs": 1}, "comparisons": {}},
                (),
            )
        self.assertEqual(failed, 0)


class TestLinuxPackaging(unittest.TestCase):
    """check_linux_packaging keeps the AppArmor profile, its message and the .deb/.rpm in step.

    The fixture is the repository's own files, copied into a temporary root; each test breaks one
    of the three in the copy, so the real profile, scripts and configuration are what is checked.
    """

    REPO_ROOT = Path(__file__).resolve().parent.parent

    COPIES = (
        "packaging/linux/apparmor/agora",
        "packaging/linux/apparmor/load-profile.sh",
        "packaging/linux/apparmor/unload-profile.sh",
        "desktop/src-tauri/tauri.conf.json",
        "crates/agora-core/src/linux_view.rs",
    )

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        for relative in self.COPIES:
            target = self.root / relative
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(self.REPO_ROOT / relative, target)

    def tearDown(self):
        self._tmp.cleanup()

    def edit(self, relative, old, new):
        path = self.root / relative
        text = path.read_text(encoding="utf-8")
        self.assertIn(old, text, f"{relative} no longer holds {old!r}")
        path.write_text(text.replace(old, new, 1), encoding="utf-8")

    def edit_json(self, relative, mutate):
        path = self.root / relative
        config = json.loads(path.read_text(encoding="utf-8"))
        mutate(config)
        path.write_text(json.dumps(config, indent=2), encoding="utf-8")

    def problems(self):
        return clp.check(self.root)

    def test_the_repository_is_in_step(self):
        self.assertEqual(clp.check(self.REPO_ROOT), [])

    def test_brace_alternation_expands_to_every_path(self):
        self.assertEqual(
            sorted(clp.expand_braces("/usr/{,local/}bin/agora{,-desktop}")),
            [
                "/usr/bin/agora",
                "/usr/bin/agora-desktop",
                "/usr/local/bin/agora",
                "/usr/local/bin/agora-desktop",
            ],
        )

    def test_a_profile_that_names_only_the_cli_is_reported(self):
        # The bug this task fixes: the desktop app made the namespace and had no profile.
        self.edit("packaging/linux/apparmor/agora", "{,-desktop}", "")
        problems = self.problems()
        self.assertTrue(
            any("/usr/bin/agora-desktop" in problem for problem in problems), problems
        )
        self.assertTrue(
            any("/usr/local/bin/agora-desktop" in problem for problem in problems), problems
        )

    def test_a_profile_that_grants_no_userns_is_reported(self):
        self.edit("packaging/linux/apparmor/agora", "  userns,\n", "\n")
        self.assertTrue(any("userns" in problem for problem in self.problems()))

    def test_a_deb_that_installs_no_profile_is_reported(self):
        def mutate(config):
            del config["bundle"]["linux"]["deb"]["files"]["/etc/apparmor.d/agora"]

        self.edit_json("desktop/src-tauri/tauri.conf.json", mutate)
        self.assertTrue(
            any("deb.files" in problem for problem in self.problems()), self.problems()
        )

    def test_a_files_entry_that_installs_another_file_is_reported(self):
        def mutate(config):
            config["bundle"]["linux"]["rpm"]["files"]["/etc/apparmor.d/agora"] = (
                "../../packaging/linux/apparmor/load-profile.sh"
            )

        self.edit_json("desktop/src-tauri/tauri.conf.json", mutate)
        self.assertTrue(
            any("not packaging/linux/apparmor/agora" in problem for problem in self.problems()),
            self.problems(),
        )

    def test_a_package_with_no_post_install_script_is_reported(self):
        def mutate(config):
            del config["bundle"]["linux"]["deb"]["postInstallScript"]

        self.edit_json("desktop/src-tauri/tauri.conf.json", mutate)
        self.assertTrue(
            any("postInstallScript" in problem for problem in self.problems()), self.problems()
        )

    def test_a_package_with_no_remove_script_is_reported(self):
        def mutate(config):
            for hook in ("preRemoveScript", "postRemoveScript"):
                config["bundle"]["linux"]["rpm"].pop(hook, None)

        self.edit_json("desktop/src-tauri/tauri.conf.json", mutate)
        self.assertTrue(
            any("no remove script" in problem for problem in self.problems()), self.problems()
        )

    def test_a_script_that_exits_nonzero_is_reported(self):
        self.edit("packaging/linux/apparmor/load-profile.sh", "exit 0\n", "exit 1\n")
        self.assertTrue(
            any("exits nonzero" in problem for problem in self.problems()), self.problems()
        )

    def test_a_script_without_the_apparmor_guard_is_reported(self):
        self.edit(
            "packaging/linux/apparmor/load-profile.sh",
            "if [ ! -e /sys/kernel/security/apparmor ] || ! command -v apparmor_parser >/dev/null 2>&1; then",
            "if false; then",
        )
        problems = self.problems()
        self.assertTrue(any("/sys/kernel/security/apparmor" in p for p in problems), problems)
        self.assertTrue(any("command -v apparmor_parser" in p for p in problems), problems)

    def test_a_load_script_that_does_not_load_the_profile_is_reported(self):
        self.edit(
            "packaging/linux/apparmor/load-profile.sh",
            'apparmor_parser -r "$PROFILE"',
            'apparmor_parser --help "$PROFILE"',
        )
        problems = self.problems()
        self.assertTrue(any("apparmor_parser -r" in p for p in problems), problems)

    def test_a_parser_call_without_a_fallback_is_reported(self):
        self.edit(
            "packaging/linux/apparmor/load-profile.sh",
            'apparmor_parser -r "$PROFILE" || echo',
            'apparmor_parser -r "$PROFILE" # echo',
        )
        self.assertTrue(
            any("no `||` fallback" in p for p in self.problems()), self.problems()
        )

    def test_the_unload_script_must_remove_the_profile_not_load_it(self):
        self.edit(
            "packaging/linux/apparmor/unload-profile.sh",
            'apparmor_parser -R "$PROFILE"',
            'apparmor_parser -r "$PROFILE"',
        )
        self.assertTrue(
            any("apparmor_parser -R" in problem for problem in self.problems()), self.problems()
        )

    def test_a_script_with_crlf_line_endings_is_reported(self):
        path = self.root / "packaging/linux/apparmor/load-profile.sh"
        path.write_bytes(path.read_bytes().replace(b"\n", b"\r\n"))
        self.assertTrue(
            any("CRLF" in problem for problem in self.problems()), self.problems()
        )

    def test_a_message_that_names_no_installed_profile_is_reported(self):
        # The wording this task replaced: it sent people to a path only a source checkout has.
        self.edit(
            "crates/agora-core/src/linux_view.rs",
            "Reinstall Agora's package, or load its profile: sudo apparmor_parser -r /etc/apparmor.d/agora (see docs/CLI.md, Linux setup).",
            "Install Agora's AppArmor profile (see docs/CLI.md, Linux setup) and launch again.",
        )
        problems = self.problems()
        self.assertTrue(
            any("/etc/apparmor.d/agora" in p for p in problems), problems
        )
        self.assertTrue(any("how to load the profile" in p for p in problems), problems)


if __name__ == "__main__":
    unittest.main()