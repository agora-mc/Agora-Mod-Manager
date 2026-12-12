#!/usr/bin/env python3
"""Standalone unit tests for compiler/compile.py pure functions.

Run with:  python compiler/test_compile.py
No pytest dependency â€” uses only stdlib (unittest, sys, tempfile, json, os, re).

Covers: validate_sha256, _get_registry_repo, _load_poll_blacklist,
        and regex DoS protections via insert_crash_signature.
"""

from __future__ import annotations

import contextlib
import hashlib
import io
import json
import logging
import os
import re
from datetime import datetime, timedelta, timezone
from pathlib import Path
import shutil
import sqlite3
import sys
import tempfile
import unittest
from unittest import mock

# Ensure we can import the compiler module from the repo root.
sys.path.insert(0, os.path.dirname(__file__))
import compile as _compile  # noqa: E402
import governance as _governance  # noqa: E402


def write_empty_known_conflicts(registry: Path) -> None:
    """A temp registry root still needs the committed governance catalog file."""
    governance = registry / "governance"
    governance.mkdir(parents=True, exist_ok=True)
    (governance / "known_conflicts.json").write_text("[]", encoding="utf-8")


# ---------------------------------------------------------------------------
# pack identity normalization
# ---------------------------------------------------------------------------

class TestNormalizePackIdentity(unittest.TestCase):
    def test_legacy_pack_id_becomes_top_level_id(self):
        item = {"pack_id": "my-pack", "name": "My Pack"}

        result = _compile.normalize_pack_identity(item)

        self.assertEqual(result["id"], "my-pack")
        self.assertEqual(result["content_type"], "pack")

    def test_pack_identity_is_unchanged(self):
        item = {"id": "my-pack", "content_type": "pack"}

        self.assertEqual(_compile.normalize_pack_identity(item), item)

    def test_matching_alias_is_accepted(self):
        item = {"id": "my-pack", "pack_id": "my-pack"}

        result = _compile.normalize_pack_identity(item)

        self.assertEqual(result["id"], "my-pack")
        self.assertEqual(result["content_type"], "pack")

    def test_mismatched_alias_is_rejected(self):
        with self.assertRaisesRegex(ValueError, "must match"):
            _compile.normalize_pack_identity({"id": "one", "pack_id": "two"})

    def test_pack_alias_cannot_claim_another_content_type(self):
        with self.assertRaisesRegex(ValueError, "content_type 'pack'"):
            _compile.normalize_pack_identity({"pack_id": "my-pack", "content_type": "mod"})

    def test_regular_registry_item_is_unchanged(self):
        item = {"id": "sodium", "content_type": "mod"}

        self.assertEqual(_compile.normalize_pack_identity(item), item)


# ---------------------------------------------------------------------------
# validate_sha256
# ---------------------------------------------------------------------------

class TestDefaultCompatibleVersions(unittest.TestCase):
    def test_pack_defaults_to_its_declared_target(self):
        pack = {"content_type": "pack", "minecraft_version": "1.20.1", "loader": "forge"}
        self.assertEqual(
            _compile.default_compatible_versions(pack),
            [{"mc_version": "1.20.1", "loader": "forge", "mod_version": "latest"}],
        )

    def test_non_pack_keeps_generic_fallback(self):
        mod = {"content_type": "mod", "minecraft_version": "1.20.1", "loader": "forge"}
        self.assertEqual(
            _compile.default_compatible_versions(mod)[0]["mc_version"], "1.21"
        )


class TestValidatePackManifest(unittest.TestCase):
    def _pack(self, **extra):
        pack = {
            "id": "p",
            "content_type": "pack",
            "minecraft_version": "1.21",
            "loader": "fabric",
            "mods": [{"id": "sodium", "status": "required"}],
        }
        pack.update(extra)
        return pack

    def _release(self, **extra):
        release = {
            "version": "1.0.0",
            "minecraft_version": "1.21",
            "loader": "fabric",
            "loader_version": "0.19.5",
            "mods": [{"id": "sodium", "version": "0.6.0", "status": "required"}],
        }
        release.update(extra)
        return release

    def test_flexible_only_pack_is_valid(self):
        _compile.validate_pack_manifest(self._pack())

    def test_locked_release_is_valid(self):
        _compile.validate_pack_manifest(self._pack(versions=[self._release()]))

    def test_locked_release_requires_every_mod_pinned(self):
        release = self._release(mods=[{"id": "sodium", "status": "required"}])
        with self.assertRaises(SystemExit):
            _compile.validate_pack_manifest(self._pack(versions=[release]))

    def test_latest_is_not_a_pin(self):
        release = self._release(mods=[{"id": "sodium", "version": "latest"}])
        with self.assertRaises(SystemExit):
            _compile.validate_pack_manifest(self._pack(versions=[release]))

    def test_duplicate_release_versions_are_rejected(self):
        with self.assertRaises(SystemExit):
            _compile.validate_pack_manifest(
                self._pack(versions=[self._release(), self._release()])
            )

    def test_unknown_status_is_rejected(self):
        with self.assertRaises(SystemExit):
            _compile.validate_pack_manifest(
                self._pack(mods=[{"id": "sodium", "status": "must-have"}])
            )

    def test_modrinth_source_needs_a_project_id(self):
        with self.assertRaises(SystemExit):
            _compile.validate_pack_manifest(
                self._pack(mods=[{"id": "x", "source": "modrinth_id"}])
            )

    def test_release_needs_a_known_loader(self):
        with self.assertRaises(SystemExit):
            _compile.validate_pack_manifest(
                self._pack(versions=[self._release(loader="rift")])
            )

    def test_locked_releases_become_compatible_versions(self):
        pack = self._pack(
            versions=[self._release(version="2.0.0", minecraft_version="1.21.1"), self._release()]
        )
        self.assertEqual(
            [entry["mod_version"] for entry in _compile.default_compatible_versions(pack)],
            ["2.0.0", "1.0.0"],
        )


class KitPackTests(unittest.TestCase):
    """``pack_role: "kit"`` marks a pack as a Kit a player adds to an existing
    instance (MASTER_SPEC §34.1 item 5).

    Browse filters on the marker, so the rules are strict: a pack may say
    ``kit``, every other value stops the compile, and the field means nothing on
    content that is not a pack.
    """

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.registry = self.tmp / "registry"
        self.registry.mkdir()
        write_empty_known_conflicts(self.registry)
        patches = [
            mock.patch.object(_compile, "REGISTRY_DIR", self.registry),
            mock.patch.object(_compile, "_hydrate_modrinth_metadata", lambda items: None),
            mock.patch.object(_compile, "_hydrate_modrinth_versions", lambda items: None),
            mock.patch.object(_compile, "_hydrate_version_changelogs", lambda items: []),
            mock.patch.object(_compile, "_load_github_token", lambda: None),
            mock.patch.object(
                _compile, "manifest_date_added", lambda path: "2026-01-01T00:00:00+00:00"
            ),
        ]
        for patch in patches:
            patch.start()
            self.addCleanup(patch.stop)
        # A pack's recipe names catalog mods, and pack_mods has a foreign key to
        # them, so the fixture provides the one mod every pack below lists.
        self.write("mods/sodium.json", self.mod())

    def write(self, rel, data):
        path = self.registry / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(data), encoding="utf-8")
        return path

    def pack(self, **extra):
        pack = {
            "id": "essentials",
            "content_type": "pack",
            "name": "Essentials",
            "minecraft_version": "1.21",
            "loader": "fabric",
            "mods": [{"id": "sodium", "status": "required"}],
        }
        pack.update(extra)
        return pack

    def mod(self, **extra):
        entry = {
            "id": "sodium",
            "name": "Sodium",
            "content_type": "mod",
            "download_strategy": "github_release",
            "source_identifier": "CaffeineMC/sodium",
        }
        entry.update(extra)
        return entry

    def compiled_rows(self):
        out = self.tmp / "out" / "registry.db"
        _compile.compile_registry(
            out, skip_sign=True, no_governance_write=True, governance_mode_str="off"
        )
        conn = sqlite3.connect(str(out))
        conn.row_factory = sqlite3.Row
        try:
            return {row["id"]: dict(row) for row in conn.execute("SELECT * FROM registry_items")}
        finally:
            conn.close()

    def refused(self, *, rel, data):
        self.write(rel, data)
        with self.assertRaises(SystemExit) as caught:
            self.compiled_rows()
        return str(caught.exception.code)

    def test_a_kit_pack_compiles_and_the_column_holds_kit(self):
        self.write("packs/essentials.json", self.pack(pack_role="kit"))
        self.assertEqual(self.compiled_rows()["essentials"]["pack_role"], "kit")

    def test_a_pack_without_the_field_compiles_as_before(self):
        self.write("packs/essentials.json", self.pack())
        row = self.compiled_rows()["essentials"]
        self.assertIsNone(row["pack_role"])
        self.assertEqual(row["content_type"], "pack")

    def test_an_unknown_role_names_the_file_and_the_allowed_value(self):
        message = self.refused(
            rel="packs/essentials.json", data=self.pack(pack_role="add-on")
        )
        self.assertIn("essentials.json", message)
        self.assertIn("pack_role", message)
        self.assertIn('"kit"', message)

    def test_a_null_role_is_not_a_kit(self):
        message = self.refused(rel="packs/essentials.json", data=self.pack(pack_role=None))
        self.assertIn("pack_role", message)

    def test_the_field_on_a_mod_is_refused(self):
        message = self.refused(rel="mods/sodium.json", data=self.mod(pack_role="kit"))
        self.assertIn("sodium.json", message)
        self.assertIn("pack_role", message)

    def test_the_field_on_another_games_entry_is_refused(self):
        entry = {
            "id": "crash-logger",
            "game": "skyrim-se",
            "name": "Crash Logger",
            "content_type": "mod",
            "download_strategy": "github_release",
            "source_identifier": "example/crash-logger",
            "game_compatibility": [{"stores": ["steam"]}],
            "pack_role": "kit",
        }
        message = self.refused(rel="games/skyrim-se/mods/crash-logger.json", data=entry)
        self.assertIn("crash-logger.json", message)
        self.assertIn("pack_role", message)


class TestValidateSha256(unittest.TestCase):
    """Tests for validate_sha256."""

    def test_valid_64_hex(self):
        """A valid 64-char hex string passes and is returned unchanged."""
        result = _compile.validate_sha256("a" * 64)
        self.assertEqual(result, "a" * 64)

    def test_valid_uppercase_hex(self):
        """Uppercase hex is accepted."""
        result = _compile.validate_sha256("A" * 64)
        self.assertEqual(result, "A" * 64)

    def test_valid_mixed_hex(self):
        """Mixed-case hex is accepted."""
        raw = "aB3dEf0123456789abcdef0123456789abcdef0123456789abcdef0123456789"
        self.assertEqual(len(raw), 64)
        result = _compile.validate_sha256(raw)
        self.assertEqual(result, raw)

    def test_none_rejected(self):
        """None raises SystemExit."""
        with self.assertRaises(SystemExit):
            _compile.validate_sha256(None)

    def test_empty_rejected(self):
        """Empty string raises SystemExit."""
        with self.assertRaises(SystemExit):
            _compile.validate_sha256("")

    def test_short_rejected(self):
        """32-char hex (too short) raises SystemExit."""
        with self.assertRaises(SystemExit):
            _compile.validate_sha256("a" * 32)

    def test_long_rejected(self):
        """65-char hex (too long) raises SystemExit."""
        with self.assertRaises(SystemExit):
            _compile.validate_sha256("a" * 65)

    def test_non_hex_rejected(self):
        """64-char string with non-hex chars raises SystemExit."""
        with self.assertRaises(SystemExit):
            _compile.validate_sha256("zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz")

    def test_non_string_rejected(self):
        """Non-string type raises SystemExit."""
        with self.assertRaises(SystemExit):
            _compile.validate_sha256(12345)


# ---------------------------------------------------------------------------
# validate_download_strategy
# ---------------------------------------------------------------------------

class TestValidateDownloadStrategy(unittest.TestCase):
    """Tests for validate_download_strategy.

    direct_hash has no resolving API, so the compiler is the only place an
    incomplete entry can be caught before it ships in a signed registry.
    """

    @staticmethod
    def _direct_hash(**overrides):
        item = {
            "id": "self-hosted-mod",
            "download_strategy": "direct_hash",
            "source_identifier": "https://example.com/files/self-hosted-mod-1.2.3.jar",
            "compatible_versions": [
                {"mc_version": "1.21", "loader": "fabric", "mod_version": "1.2.3"}
            ],
        }
        item.update(overrides)
        return item

    def test_known_strategies_pass_through(self):
        # hand-pinned strategies (direct_hash, technic_pack) are validated
        # separately below with their full contract
        for strategy in ("github_release", "modrinth_id", "curated_pack"):
            item = {"id": "x", "download_strategy": strategy}
            self.assertEqual(_compile.validate_download_strategy(item), strategy)

    def test_unknown_strategy_rejected(self):
        with self.assertRaises(SystemExit):
            _compile.validate_download_strategy({"id": "x", "download_strategy": "ftp_mirror"})

    def test_missing_strategy_rejected(self):
        with self.assertRaises(SystemExit):
            _compile.validate_download_strategy({"id": "x"})

    def test_complete_direct_hash_accepted(self):
        self.assertEqual(
            _compile.validate_download_strategy(self._direct_hash()), "direct_hash"
        )

    def test_direct_hash_requires_https(self):
        with self.assertRaises(SystemExit):
            _compile.validate_download_strategy(
                self._direct_hash(source_identifier="http://example.com/files/mod-1.0.0.jar")
            )

    def test_direct_hash_requires_a_filename_in_the_url(self):
        """The launcher names the file from the URL's last segment."""
        with self.assertRaises(SystemExit):
            _compile.validate_download_strategy(
                self._direct_hash(source_identifier="https://example.com/download?id=12")
            )

    def test_direct_hash_requires_explicit_compatible_versions(self):
        with self.assertRaises(SystemExit):
            _compile.validate_download_strategy(self._direct_hash(compatible_versions=[]))
        item = self._direct_hash()
        del item["compatible_versions"]
        with self.assertRaises(SystemExit):
            _compile.validate_download_strategy(item)

    def test_direct_hash_rejects_the_latest_placeholder(self):
        """'latest' is the unhydrated default; it cannot name a pinned file."""
        with self.assertRaises(SystemExit):
            _compile.validate_download_strategy(
                self._direct_hash(
                    compatible_versions=[
                        {"mc_version": "1.21", "loader": "fabric", "mod_version": "latest"}
                    ]
                )
            )

    def test_direct_hash_rejects_incomplete_version_entries(self):
        for entry in (
            {"mc_version": "1.21", "loader": "fabric"},
            {"mc_version": "1.21", "mod_version": "1.0.0"},
            {"loader": "fabric", "mod_version": "1.0.0"},
            "not-an-object",
        ):
            with self.assertRaises(SystemExit):
                _compile.validate_download_strategy(
                    self._direct_hash(compatible_versions=[entry])
                )

    @staticmethod
    def _technic_pack(**overrides):
        item = {
            "id": "technic-promoted-pack",
            "download_strategy": "technic_pack",
            "source_identifier": "http://192.99.59.1/files/pack.zip",
            "compatible_versions": [
                {"mc_version": "1.21.1", "loader": "forge", "mod_version": "1.0.0"}
            ],
        }
        item.update(overrides)
        return item

    def test_complete_technic_pack_accepted(self):
        self.assertEqual(
            _compile.validate_download_strategy(self._technic_pack()), "technic_pack"
        )

    def test_technic_pack_permits_plain_http(self):
        # The curator-pinned SHA-256 is out-of-band, so a plain-HTTP host is
        # acceptable for technic_pack (unlike direct_hash).
        for url in (
            "http://example.com/files/pack.zip",
            "https://example.com/files/pack.zip",
        ):
            self.assertEqual(
                _compile.validate_download_strategy(self._technic_pack(source_identifier=url)),
                "technic_pack",
            )

    def test_technic_pack_rejects_other_schemes(self):
        with self.assertRaises(SystemExit):
            _compile.validate_download_strategy(
                self._technic_pack(source_identifier="ftp://example.com/files/pack.zip")
            )

    def test_technic_pack_requires_a_filename_in_the_url(self):
        with self.assertRaises(SystemExit):
            _compile.validate_download_strategy(
                self._technic_pack(source_identifier="http://example.com/download?id=12")
            )

    def test_technic_pack_requires_explicit_compatible_versions(self):
        with self.assertRaises(SystemExit):
            _compile.validate_download_strategy(self._technic_pack(compatible_versions=[]))

    def test_technic_pack_rejects_the_latest_placeholder(self):
        with self.assertRaises(SystemExit):
            _compile.validate_download_strategy(
                self._technic_pack(
                    compatible_versions=[
                        {"mc_version": "1.21", "loader": "forge", "mod_version": "latest"}
                    ]
                )
            )

    def test_technic_pack_rejects_incomplete_version_entries(self):
        with self.assertRaises(SystemExit):
            _compile.validate_download_strategy(
                self._technic_pack(compatible_versions=[{"mc_version": "1.21", "loader": "forge"}])
            )

    @staticmethod
    def _provider_pack(**overrides):
        item = {
            "id": "tekkit-classic",
            "content_type": "pack",
            "download_strategy": "provider_pack",
            "source_identifier": "technic:tekkit@3.1.2",
            "compatible_versions": [
                {"mc_version": "1.2.5", "loader": "forge", "mod_version": "3.1.2"}
            ],
        }
        item.update(overrides)
        return item

    def test_provider_pack_accepts_official_and_plugin_providers(self):
        for identifier in (
            "technic:tekkit@3.1.2",
            "acme.packs/shelf:project:12@build-7",
        ):
            self.assertEqual(
                _compile.validate_download_strategy(
                    self._provider_pack(source_identifier=identifier)
                ),
                "provider_pack",
            )

    def test_provider_pack_requires_a_pinned_version(self):
        for identifier in ("technic:tekkit", "tekkit@3.1.2", "technic:@1", "Technic:x@1"):
            with self.assertRaises(SystemExit, msg=identifier):
                _compile.validate_download_strategy(
                    self._provider_pack(source_identifier=identifier)
                )

    def test_provider_pack_requires_explicit_compatible_versions(self):
        with self.assertRaises(SystemExit):
            _compile.validate_download_strategy(self._provider_pack(compatible_versions=[]))

    def test_provider_pack_needs_no_recipe_and_accepts_none(self):
        _compile.validate_pack_manifest(self._provider_pack())
        with self.assertRaises(SystemExit):
            _compile.validate_pack_manifest(self._provider_pack(mods=[{"id": "sodium"}]))

    def test_provider_pack_is_only_for_packs_and_stands_alone(self):
        with self.assertRaises(SystemExit):
            _compile.normalize_download_sources(self._provider_pack(content_type="mod"))
        combined = self._provider_pack()
        combined["download_sources"] = [
            {"strategy": "provider_pack", "identifier": "technic:tekkit@3.1.2"},
            {"strategy": "modrinth_id", "identifier": "AANobbMI"},
        ]
        with self.assertRaises(SystemExit):
            _compile.normalize_download_sources(combined)
        self.assertEqual(
            _compile.normalize_download_sources(self._provider_pack()),
            [{"strategy": "provider_pack", "identifier": "technic:tekkit@3.1.2"}],
        )


# ---------------------------------------------------------------------------
# _get_registry_repo
# ---------------------------------------------------------------------------

class TestGetRegistryRepo(unittest.TestCase):
    """Tests for _get_registry_repo."""

    def setUp(self):
        self._saved: dict[str, str | None] = {}
        for key in ("AGORA_REGISTRY_REPO", "GITHUB_REPOSITORY"):
            self._saved[key] = os.environ.pop(key, None)

    def tearDown(self):
        for key, val in self._saved.items():
            if val is not None:
                os.environ[key] = val
            else:
                os.environ.pop(key, None)

    def test_env_var_agora_registry_repo(self):
        """AGORA_REGISTRY_REPO takes precedence and is returned."""
        os.environ["AGORA_REGISTRY_REPO"] = "test/repo"
        self.assertEqual(_compile._get_registry_repo(), "test/repo")

    def test_github_fallback(self):
        """When AGORA_REGISTRY_REPO is unset, GITHUB_REPOSITORY is used."""
        os.environ.pop("AGORA_REGISTRY_REPO", None)
        os.environ["GITHUB_REPOSITORY"] = "gh/test"
        self.assertEqual(_compile._get_registry_repo(), "gh/test")

    def test_missing_configuration_fails_closed(self):
        """When both env vars are unset, compilation fails clearly."""
        os.environ.pop("AGORA_REGISTRY_REPO", None)
        os.environ.pop("GITHUB_REPOSITORY", None)
        with self.assertRaisesRegex(RuntimeError, "AGORA_REGISTRY_REPO"):
            _compile._get_registry_repo()

    def test_priority_agora_over_github(self):
        """AGORA_REGISTRY_REPO wins over GITHUB_REPOSITORY when both are set."""
        os.environ["AGORA_REGISTRY_REPO"] = "owner/first"
        os.environ["GITHUB_REPOSITORY"] = "owner/second"
        self.assertEqual(_compile._get_registry_repo(), "owner/first")


# ---------------------------------------------------------------------------
# _load_poll_blacklist
# ---------------------------------------------------------------------------

class TestLoadPollBlacklist(unittest.TestCase):
    """Tests for _load_poll_blacklist."""

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self._patch = mock.patch.object(_compile, "REGISTRY_DIR", Path(self._tmp.name))
        self._patch.start()
        self.target = Path(self._tmp.name) / "governance" / "poll_blacklist.json"
        self.target.parent.mkdir(parents=True, exist_ok=True)

    def tearDown(self):
        self._patch.stop()
        self._tmp.cleanup()

    def _write(self, text: str) -> None:
        self.target.write_text(text, encoding="utf-8")

    def test_valid_json_returns_lowercase_set(self):
        """Valid JSON with usernames is returned as a lowercase set."""
        self._write(json.dumps({"usernames": ["Alice", "BOB"]}))
        self.assertEqual(_compile._load_poll_blacklist(), {"alice", "bob"})

    def test_missing_file_stops_the_run_and_names_the_file(self):
        """A committed governance input must exist; absence is not an empty poll list."""
        with self.assertRaisesRegex(_compile.GovernanceError, "poll_blacklist.json"):
            _compile._load_poll_blacklist()

    def test_malformed_json_stops_the_run_and_names_the_file(self):
        """Invalid JSON must stop rather than count blacklisted users' votes."""
        self._write("{not valid json!!!")
        with self.assertRaisesRegex(_compile.GovernanceError, "poll_blacklist.json"):
            _compile._load_poll_blacklist()

    def test_wrong_shape_stops_the_run(self):
        """A JSON object without a usernames list is malformed."""
        self._write(json.dumps({"names": ["alice"]}))
        with self.assertRaisesRegex(_compile.GovernanceError, "usernames"):
            _compile._load_poll_blacklist()

    def test_override_returns_empty_and_logs_when_missing(self):
        """The maintainer override logs the skipped input and proceeds."""
        with self.assertLogs("compiler", level="WARNING") as logs:
            result = _compile._load_poll_blacklist(allow_partial=True)
        self.assertEqual(result, set())
        self.assertTrue(any("poll_blacklist.json" in line for line in logs.output))

    def test_override_returns_empty_and_logs_when_malformed(self):
        """The maintainer override logs the skipped malformed input and proceeds."""
        self._write("{not valid json!!!")
        with self.assertLogs("compiler", level="WARNING") as logs:
            result = _compile._load_poll_blacklist(allow_partial=True)
        self.assertEqual(result, set())
        self.assertTrue(any("poll_blacklist.json" in line for line in logs.output))


# ---------------------------------------------------------------------------
# Regex DoS protections (via insert_crash_signature)
# ---------------------------------------------------------------------------

class TestRegexDosProtection(unittest.TestCase):
    """Tests for regex DoS protections in insert_crash_signature."""

    def _create_schema(self, conn):
        """Create the crash_signatures table in *conn*."""
        conn.execute("""
            CREATE TABLE IF NOT EXISTS crash_signatures (
                id TEXT PRIMARY KEY,
                name TEXT,
                games_json TEXT NOT NULL,
                regex_pattern TEXT,
                level TEXT,
                cause TEXT,
                text TEXT,
                action_kind TEXT,
                action_content_key TEXT,
                action_label TEXT
            )
        """)

    def setUp(self):
        self._conn = _compile.sqlite3.connect(":memory:")
        self._create_schema(self._conn)
        self._rejected: list[int] = [0]

    def tearDown(self):
        self._conn.close()

    def _signature(self, **overrides):
        sig = {
            "id": "example_signature",
            "name": "Example Crash",
            "games": ["minecraft"],
            "regex_pattern": r"java\.lang\.ExampleException",
            "text": "An example thing failed.",
        }
        sig.update(overrides)
        return sig

    def test_long_pattern_rejected(self):
        """A pattern >256 characters is rejected."""
        long_pattern = "a" * 257
        sig = self._signature(id="long_test", regex_pattern=long_pattern)
        _compile.insert_crash_signature(self._conn, sig, self._rejected)
        self.assertEqual(self._rejected[0], 1)
        # Should not have been inserted.
        row = self._conn.execute(
            "SELECT id FROM crash_signatures WHERE id = ?", ("long_test",)
        ).fetchone()
        self.assertIsNone(row)

    def test_valid_pattern_accepted(self):
        """A normal short pattern is accepted and inserted."""
        sig = self._signature(
            id="nullptr_test",
            name="Null Pointer",
            regex_pattern=r"java\.lang\.NullPointerException",
            text="A null pointer was the failure.",
        )
        _compile.insert_crash_signature(self._conn, sig, self._rejected)
        self.assertEqual(self._rejected[0], 0)
        row = self._conn.execute(
            "SELECT id, regex_pattern FROM crash_signatures WHERE id = ?",
            ("nullptr_test",),
        ).fetchone()
        self.assertIsNotNone(row)
        self.assertEqual(row[0], "nullptr_test")
        self.assertEqual(row[1], r"java\.lang\.NullPointerException")

    def test_invalid_regex_rejected(self):
        """An invalid regex pattern is rejected."""
        sig = self._signature(id="bad_regex", regex_pattern="[invalid(regex")
        _compile.insert_crash_signature(self._conn, sig, self._rejected)
        self.assertEqual(self._rejected[0], 1)

    def test_exact_256_pattern_accepted(self):
        """A pattern exactly 256 characters is accepted (boundary)."""
        pattern_256 = "a" * 256
        sig = self._signature(id="boundary_test", regex_pattern=pattern_256)
        _compile.insert_crash_signature(self._conn, sig, self._rejected)
        self.assertEqual(self._rejected[0], 0)
        row = self._conn.execute(
            "SELECT id FROM crash_signatures WHERE id = ?", ("boundary_test",)
        ).fetchone()
        self.assertIsNotNone(row)


class TestCrashSignatureFormat(unittest.TestCase):
    """V2 signature validation: the app converts every row into a crash rule."""

    def _create_schema(self, conn):
        conn.execute("""
            CREATE TABLE IF NOT EXISTS crash_signatures (
                id TEXT PRIMARY KEY,
                name TEXT,
                games_json TEXT NOT NULL,
                regex_pattern TEXT,
                level TEXT,
                cause TEXT,
                text TEXT,
                action_kind TEXT,
                action_content_key TEXT,
                action_label TEXT
            )
        """)

    def setUp(self):
        self._conn = _compile.sqlite3.connect(":memory:")
        self._create_schema(self._conn)
        self._rejected: list[int] = [0]

    def tearDown(self):
        self._conn.close()

    def _signature(self, **overrides):
        sig = {
            "id": "example_signature",
            "name": "Example Crash",
            "games": ["skyrim-se"],
            "regex_pattern": r"Unhandled exception",
            "text": "An example thing failed.",
        }
        sig.update(overrides)
        return sig

    def test_defaults_are_possible_and_other(self):
        _compile.insert_crash_signature(self._conn, self._signature(), self._rejected)
        self.assertEqual(self._rejected[0], 0)
        row = self._conn.execute(
            "SELECT games_json, level, cause, action_kind FROM crash_signatures"
        ).fetchone()
        self.assertEqual(row, ('["skyrim-se"]', "possible", "other", None))

    def test_missing_games_is_rejected(self):
        sig = self._signature()
        del sig["games"]
        _compile.insert_crash_signature(self._conn, sig, self._rejected)
        self.assertEqual(self._rejected[0], 1)

    def test_empty_games_is_rejected(self):
        _compile.insert_crash_signature(
            self._conn, self._signature(games=[]), self._rejected
        )
        self.assertEqual(self._rejected[0], 1)

    def test_level_must_be_possible_or_likely(self):
        _compile.insert_crash_signature(
            self._conn, self._signature(level="very_likely"), self._rejected
        )
        self.assertEqual(self._rejected[0], 1)

    def test_unknown_cause_is_rejected(self):
        _compile.insert_crash_signature(
            self._conn, self._signature(cause="banana"), self._rejected
        )
        self.assertEqual(self._rejected[0], 1)

    def test_install_action_needs_a_content_key(self):
        _compile.insert_crash_signature(
            self._conn,
            self._signature(action={"kind": "install_content"}),
            self._rejected,
        )
        self.assertEqual(self._rejected[0], 1)

    def test_action_is_stored(self):
        _compile.insert_crash_signature(
            self._conn,
            self._signature(
                level="likely",
                cause="missing_requirement",
                action={
                    "kind": "install_content",
                    "content_key": "example-api",
                    "label": "Install Example API",
                },
            ),
            self._rejected,
        )
        self.assertEqual(self._rejected[0], 0)
        row = self._conn.execute(
            "SELECT level, cause, action_kind, action_content_key, action_label "
            "FROM crash_signatures"
        ).fetchone()
        self.assertEqual(
            row,
            ("likely", "missing_requirement", "install_content", "example-api", "Install Example API"),
        )

    def test_rust_incompatible_regex_is_rejected(self):
        """The app runs Rust's regex crate, which has no look-around or backreferences.

        A pattern Python accepts but Rust refuses compiles into the catalog and then makes
        the row unreadable at run time, so the compiler must refuse it here.
        """
        _compile.insert_crash_signature(
            self._conn,
            self._signature(id="lookahead", regex_pattern="(?=abc)"),
            self._rejected,
        )
        self.assertEqual(self._rejected[0], 1)
        row = self._conn.execute(
            "SELECT id FROM crash_signatures WHERE id = ?", ("lookahead",)
        ).fetchone()
        self.assertIsNone(row)

    def test_duplicate_id_is_rejected_not_a_crash(self):
        """Two signature files may carry the same id; the second is skipped, never fatal.

        The app promises one bad row never stops the others, and the nightly compile keeps
        going. A bare INSERT on the primary key raises IntegrityError and loses the whole
        catalog instead.
        """
        _compile.insert_crash_signature(self._conn, self._signature(id="dupe"), self._rejected)
        try:
            _compile.insert_crash_signature(
                self._conn,
                self._signature(id="dupe", regex_pattern="Another invented line"),
                self._rejected,
            )
        except _compile.sqlite3.IntegrityError:
            self.fail("a duplicate id raised instead of being rejected")
        self.assertEqual(self._rejected[0], 1)
        rows = self._conn.execute(
            "SELECT COUNT(*) FROM crash_signatures WHERE id = ?", ("dupe",)
        ).fetchone()
        self.assertEqual(rows[0], 1)


# ---------------------------------------------------------------------------
# normalize_download_sources
# ---------------------------------------------------------------------------

class TestNormalizeDownloadSources(unittest.TestCase):
    """Tests for normalize_download_sources.

    The ordered source list is what the launcher walks at install time, so a
    manifest that states its sources ambiguously must fail here rather than
    ship a fallback that silently resolves to the wrong file.
    """

    def test_explicit_list_keeps_curator_order(self):
        item = {
            "id": "sodium",
            "download_sources": [
                {"strategy": "modrinth_id", "identifier": "AANobbMI"},
                {"strategy": "github_release", "identifier": "CaffeineMC/sodium"},
            ],
        }
        sources = _compile.normalize_download_sources(item)
        self.assertEqual(
            sources,
            [
                {"strategy": "modrinth_id", "identifier": "AANobbMI"},
                {"strategy": "github_release", "identifier": "CaffeineMC/sodium"},
            ],
        )

    def test_legacy_columns_are_derived_from_the_preferred_source(self):
        item = {
            "id": "sodium",
            "download_sources": [
                {"strategy": "modrinth_id", "identifier": "AANobbMI"},
                {"strategy": "github_release", "identifier": "CaffeineMC/sodium"},
            ],
        }
        _compile.normalize_download_sources(item)
        self.assertEqual(item["download_strategy"], "modrinth_id")
        self.assertEqual(item["source_identifier"], "AANobbMI")

    def test_modrinth_id_is_surfaced_from_the_list(self):
        # Hydration and the website's Modrinth link both read modrinth_id, so a
        # project id stated only inside the list must still reach them.
        item = {
            "id": "iris",
            "download_sources": [
                {"strategy": "github_release", "identifier": "IrisShaders/Iris"},
                {"strategy": "modrinth_id", "identifier": "YL57xq9U"},
            ],
        }
        _compile.normalize_download_sources(item)
        self.assertEqual(item["modrinth_id"], "YL57xq9U")

    def test_legacy_manifest_keeps_its_implicit_modrinth_fallback(self):
        item = {
            "id": "iris",
            "download_strategy": "github_release",
            "source_identifier": "IrisShaders/Iris",
            "modrinth_id": "YL57xq9U",
        }
        self.assertEqual(
            _compile.normalize_download_sources(item),
            [
                {"strategy": "github_release", "identifier": "IrisShaders/Iris"},
                {"strategy": "modrinth_id", "identifier": "YL57xq9U"},
            ],
        )

    def test_modrinth_primary_is_not_duplicated_as_its_own_fallback(self):
        item = {
            "id": "sodium",
            "download_strategy": "modrinth_id",
            "source_identifier": "AANobbMI",
            "modrinth_id": "AANobbMI",
        }
        self.assertEqual(
            _compile.normalize_download_sources(item),
            [{"strategy": "modrinth_id", "identifier": "AANobbMI"}],
        )

    def test_repeated_source_is_dropped(self):
        item = {
            "id": "dup",
            "download_sources": [
                {"strategy": "modrinth_id", "identifier": "AANobbMI"},
                {"strategy": "modrinth_id", "identifier": "AANobbMI"},
            ],
        }
        self.assertEqual(len(_compile.normalize_download_sources(item)), 1)

    def test_contradicting_legacy_pair_is_rejected(self):
        item = {
            "id": "conflict",
            "download_strategy": "github_release",
            "source_identifier": "owner/repo",
            "download_sources": [{"strategy": "modrinth_id", "identifier": "AANobbMI"}],
        }
        with self.assertRaises(SystemExit):
            _compile.normalize_download_sources(item)

    def test_invalid_entries_are_rejected(self):
        cases = [
            ("empty list", {"id": "x", "download_sources": []}),
            ("not a list", {"id": "x", "download_sources": {"strategy": "modrinth_id"}}),
            (
                "unknown strategy",
                {"id": "x", "download_sources": [{"strategy": "ftp", "identifier": "a"}]},
            ),
            (
                "missing identifier",
                {"id": "x", "download_sources": [{"strategy": "modrinth_id"}]},
            ),
        ]
        for why, item in cases:
            with self.subTest(why=why), self.assertRaises(SystemExit):
                _compile.normalize_download_sources(item)

    def test_a_pinned_fallback_is_held_to_the_pinned_contract(self):
        # The whole point of a fallback is that it runs when the preferred
        # source is down; an unchecked one would only fail then.
        item = {
            "id": "mirrored",
            "download_sources": [
                {"strategy": "modrinth_id", "identifier": "AANobbMI"},
                {"strategy": "direct_hash", "identifier": "http://mirror.example.com/mod.jar"},
            ],
            "compatible_versions": [
                {"mc_version": "1.21", "loader": "fabric", "mod_version": "1.0.0"}
            ],
        }
        with self.assertRaises(SystemExit):
            _compile.normalize_download_sources(item)

    def test_a_valid_pinned_fallback_is_accepted(self):
        item = {
            "id": "mirrored",
            "download_sources": [
                {"strategy": "modrinth_id", "identifier": "AANobbMI"},
                {"strategy": "direct_hash", "identifier": "https://mirror.example.com/mod-1.0.0.jar"},
            ],
            "compatible_versions": [
                {"mc_version": "1.21", "loader": "fabric", "mod_version": "1.0.0"}
            ],
        }
        self.assertEqual(len(_compile.normalize_download_sources(item)), 2)


class TestRegexTimeoutBudget(unittest.TestCase):
    """Tests for _test_regex_timeout.

    The budget is meant to measure the *regex*. On Windows it used to time the
    whole subprocess, so Python's interpreter startup was charged to the
    pattern and a linear regex got rejected as catastrophic backtracking
    whenever the build host was busy -- silently dropping a valid crash
    signature from the shipped registry.
    """

    def test_linear_pattern_is_accepted(self):
        # Comfortably longer than the search, far shorter than interpreter
        # startup on Windows: this fails if startup is being counted.
        self.assertTrue(
            _compile._test_regex_timeout(re.compile(r"Mixin apply failed"), timeout_secs=0.5)
        )

    def test_catastrophic_pattern_is_rejected(self):
        # The corpus is 100k 'a' with no 'b', so the engine must try every
        # partition of the run before failing: genuinely exponential. The
        # backtracking is the point -- this pattern is the fixture that proves
        # the timeout guard keeps such a signature out of the shipped registry.
        self.assertFalse(
            _compile._test_regex_timeout(re.compile(r"(a+)+b"))  # codeql[py/redos]
        )


class TestCleanVersionWindow(unittest.TestCase):
    """Tests for _clean_version_window.

    A window narrows a curated conflict to the releases it actually applies to.
    Getting this wrong in the narrowing direction is the dangerous one: the
    launcher would stop warning about a pair a curator vouched for, so anything
    unrecognizable has to collapse to "any version".
    """

    def test_ranges_are_trimmed_and_kept_in_order(self):
        self.assertEqual(
            _compile._clean_version_window(["  >=2.3 ", "<3.0"]),
            [">=2.3", "<3.0"],
        )

    def test_missing_or_wrong_type_is_unconditional(self):
        for raw in (None, "", ">=2.3", {}, 5):
            self.assertEqual(_compile._clean_version_window(raw), [])

    def test_wildcard_collapses_to_unconditional(self):
        self.assertEqual(_compile._clean_version_window(["*"]), [])
        self.assertEqual(_compile._clean_version_window([">=1.0", "*"]), [])

    def test_non_string_members_are_dropped(self):
        self.assertEqual(_compile._clean_version_window([">=1.0", 7, None]), [">=1.0"])


class TestLoadKnownConflicts(unittest.TestCase):
    """Tests for load_known_conflicts, focused on the pair-normalization swap.

    Rows are stored with the lexicographically smaller id in mod_a_id. The
    version windows belong to the mods, so they have to travel with them --
    applying A's window to B would silently mis-scope every reversed entry.
    """

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self._patch = mock.patch.object(_compile, "REGISTRY_DIR", Path(self._tmp.name))
        self._patch.start()
        gov = Path(self._tmp.name) / "governance"
        gov.mkdir(parents=True)
        self.path = gov / "known_conflicts.json"
        self.conn = sqlite3.connect(":memory:")
        self.conn.execute(
            """CREATE TABLE known_conflicts (
                   mod_a_id TEXT, mod_b_id TEXT, severity TEXT,
                   mitigated_by_json TEXT, notes TEXT,
                   mod_a_versions_json TEXT, mod_b_versions_json TEXT,
                   version_grammar TEXT,
                   PRIMARY KEY (mod_a_id, mod_b_id))"""
        )

    def tearDown(self):
        self.conn.close()
        self._patch.stop()
        self._tmp.cleanup()

    def _write(self, text: str) -> None:
        self.path.write_text(text, encoding="utf-8")

    def _load(self, entries, *, allow_partial: bool = False):
        self._write(json.dumps(entries))
        count = _compile.load_known_conflicts(self.conn, allow_partial=allow_partial)
        rows = self.conn.execute(
            "SELECT mod_a_id, mod_b_id, mod_a_versions_json,"
            " mod_b_versions_json, version_grammar FROM known_conflicts"
        ).fetchall()
        return count, rows

    def test_window_follows_its_mod_through_the_swap(self):
        # "zebra" sorts after "alpha", so the pair is stored reversed.
        _, rows = self._load([
            {"a": "zebra", "b": "alpha", "severity": "hard",
             "a_versions": [">=2.3"], "b_versions": ["<1.0"]},
        ])
        self.assertEqual(len(rows), 1)
        mod_a, mod_b, a_json, b_json, _ = rows[0]
        self.assertEqual((mod_a, mod_b), ("alpha", "zebra"))
        self.assertEqual(json.loads(a_json), ["<1.0"])
        self.assertEqual(json.loads(b_json), [">=2.3"])

    def test_absent_windows_store_null(self):
        _, rows = self._load([{"a": "alpha", "b": "zebra", "severity": "hard"}])
        _, _, a_json, b_json, grammar = rows[0]
        self.assertIsNone(a_json)
        self.assertIsNone(b_json)
        self.assertEqual(grammar, "fabric")

    def test_unknown_grammar_falls_back_to_fabric(self):
        _, rows = self._load([
            {"a": "alpha", "b": "zebra", "severity": "hard",
             "version_grammar": "gradle", "a_versions": [">=1"]},
        ])
        self.assertEqual(rows[0][4], "fabric")

    def test_maven_grammar_is_preserved(self):
        _, rows = self._load([
            {"a": "alpha", "b": "zebra", "severity": "hard",
             "version_grammar": "Maven", "a_versions": ["[1.0,2.0)"]},
        ])
        self.assertEqual(rows[0][4], "maven")

    def test_missing_file_stops_the_run_and_names_the_file(self):
        with self.assertRaisesRegex(_compile.GovernanceError, "known_conflicts.json"):
            _compile.load_known_conflicts(self.conn)

    def test_malformed_json_stops_the_run_and_names_the_file(self):
        self._write("{not valid json!!!")
        with self.assertRaisesRegex(_compile.GovernanceError, "known_conflicts.json"):
            _compile.load_known_conflicts(self.conn)

    def test_non_array_stops_the_run(self):
        self._write(json.dumps({"a": "alpha", "b": "zebra"}))
        with self.assertRaisesRegex(_compile.GovernanceError, "known_conflicts.json"):
            _compile.load_known_conflicts(self.conn)

    def test_non_object_entry_stops_the_run(self):
        self._write(json.dumps(["alpha"]))
        with self.assertRaisesRegex(_compile.GovernanceError, "known_conflicts.json"):
            _compile.load_known_conflicts(self.conn)

    def test_override_proceeds_and_logs_when_missing(self):
        with self.assertLogs("compiler", level="WARNING") as logs:
            count = _compile.load_known_conflicts(self.conn, allow_partial=True)
        self.assertEqual(count, 0)
        self.assertTrue(any("known_conflicts.json" in line for line in logs.output))

    def test_override_proceeds_and_logs_when_malformed(self):
        self._write("{not valid json!!!")
        with self.assertLogs("compiler", level="WARNING") as logs:
            count = _compile.load_known_conflicts(self.conn, allow_partial=True)
        self.assertEqual(count, 0)
        self.assertTrue(any("known_conflicts.json" in line for line in logs.output))


# ---------------------------------------------------------------------------
# Catalog entries for other games (MASTER_SPEC §26.8, REGISTRY_CURATION_REFERENCE)
# ---------------------------------------------------------------------------

# A stand-in for a game package. The real Skyrim package declares no frameworks
# yet, so the fixture declares SKSE to exercise a satisfiable requirement.
FIXTURE_PACKAGE = {
    "id": "agora.test-creation",
    "games": [
        {
            "id": "skyrim-se",
            "stores": [{"store": "steam", "product": "1"}, {"store": "gog", "product": "2"}],
            "framework_ids": [],
        }
    ],
    "frameworks": [
        {"id": "skse", "game": "skyrim-se", "name": "SKSE", "version": "2.2.6"},
    ],
}


def _skyrim_github_entry(item_id="crash-logger"):
    return {
        "id": item_id,
        "name": "CrashLogger",
        "content_type": "mod",
        "author": "Example",
        "license": "MIT",
        "game": "skyrim-se",
        "download_strategy": "github_release",
        "source_identifier": "example-author/crash-logger",
        "sha256": "a" * 64,
        "game_compatibility": [
            {
                "stores": ["steam", "gog"],
                "game_versions": ["1.6.1170.*", "1.6.1179.0"],
                "requires": [{"framework": "skse", "min_version": "2.2.6"}],
                "asset": "CrashLogger-*.7z",
            }
        ],
        "curator_note": "Logs crashes.",
        "base_categories": ["tools"],
    }


def _skyrim_direct_entry(item_id="skyrim-archive-mod", url="https://example.com/files/Mod-1.0.zip"):
    return {
        "id": item_id,
        "name": "Archive Mod",
        "content_type": "mod",
        "author": "Example",
        "license": "LicenseRef-Proprietary",
        "game": "skyrim-se",
        "download_strategy": "direct_hash",
        "source_identifier": url,
        "sha256": "b" * 64,
        "game_compatibility": [{"stores": ["steam"], "game_versions": ["1.6.1170.0"]}],
        "curator_note": "",
        "base_categories": ["content"],
    }


def _skyrim_manual_entry(
    item_id="address-library",
    url="https://www.nexusmods.com/skyrimspecialedition/mods/32444",
):
    return {
        "id": item_id,
        "name": "Address Library for SKSE Plugins",
        "content_type": "mod",
        "author": "meh321",
        "license": "MIT",
        "game": "skyrim-se",
        "download_strategy": "manual_link",
        "source_identifier": url,
        "game_compatibility": [
            {
                "stores": ["steam", "gog"],
                "game_versions": ["1.6.*"],
                "requires": [{"framework": "skse", "min_version": "2.2.6"}],
                "asset": "*-32444-*.zip",
                "download_hint": "Main file: Address Library for SKSE Plugins",
            }
        ],
    }


def _minecraft_direct_entry(item_id="minecraft-pinned-mod"):
    return {
        "id": item_id,
        "name": "Pinned Mod",
        "content_type": "mod",
        "author": "Example",
        "license": "LicenseRef-Proprietary",
        "download_strategy": "direct_hash",
        "source_identifier": "https://example.com/files/pinned-1.0.0.jar",
        "sha256": "c" * 64,
        "compatible_versions": [
            {"mc_version": "1.21", "loader": "fabric", "mod_version": "1.0.0"},
        ],
        "curator_note": "",
        "base_categories": ["content"],
    }


class OtherGameDeclarationTests(unittest.TestCase):
    """What the game packages declare, read from their JSON."""

    def test_real_packages_declare_skyrim_and_the_tracer_games(self):
        declared = _compile.load_game_declarations()
        self.assertEqual(declared["skyrim-se"].stores, frozenset({"steam", "gog"}))
        self.assertEqual(declared["valheim"].stores, frozenset({"steam"}))
        self.assertEqual(declared["witcher-3"].stores, frozenset({"gog"}))
        self.assertNotIn("minecraft", declared)

    def test_minecraft_cannot_be_declared_by_a_package(self):
        with tempfile.TemporaryDirectory() as tmp:
            package = Path(tmp) / "package.json"
            package.write_text(json.dumps({"games": [{"id": "minecraft", "stores": []}]}), encoding="utf-8")
            with self.assertRaises(SystemExit) as caught:
                _compile.load_game_declarations([package])
        self.assertIn("minecraft", str(caught.exception.code))

    def test_a_game_declared_twice_is_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            first, second = Path(tmp) / "a.json", Path(tmp) / "b.json"
            game = {"games": [{"id": "skyrim-se", "stores": []}]}
            first.write_text(json.dumps(game), encoding="utf-8")
            second.write_text(json.dumps(game), encoding="utf-8")
            with self.assertRaises(SystemExit) as caught:
                _compile.load_game_declarations([first, second])
        self.assertIn("skyrim-se", str(caught.exception.code))


class OtherGameEntryTests(unittest.TestCase):
    """Entries for other games compile through the real pipeline. Every rule they
    break is refused, and the refusal names the file and the field."""

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.registry = self.tmp / "registry"
        self.registry.mkdir()
        write_empty_known_conflicts(self.registry)
        self.package = self.tmp / "package.json"
        self.package.write_text(json.dumps(FIXTURE_PACKAGE), encoding="utf-8")
        patches = [
            mock.patch.object(_compile, "REGISTRY_DIR", self.registry),
            mock.patch.object(_compile, "game_package_paths", lambda: [self.package]),
            mock.patch.object(_compile, "_hydrate_modrinth_metadata", lambda items: None),
            mock.patch.object(_compile, "_hydrate_modrinth_versions", lambda items: None),
            mock.patch.object(_compile, "_hydrate_version_changelogs", lambda items: []),
            mock.patch.object(_compile, "_load_github_token", lambda: None),
            mock.patch.object(
                _compile, "manifest_date_added", lambda path: "2026-01-01T00:00:00+00:00"
            ),
        ]
        for patch in patches:
            patch.start()
            self.addCleanup(patch.stop)

    def reset_registry(self):
        shutil.rmtree(self.registry)
        self.registry.mkdir()
        write_empty_known_conflicts(self.registry)

    def write(self, rel, data):
        path = self.registry / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(data), encoding="utf-8")
        return path

    def skyrim_entry_at(self, data, rel=None):
        return self.write(rel or f"games/skyrim-se/mods/{data['id']}.json", data)

    def compile(self):
        out = self.tmp / "out" / "registry.db"
        _compile.compile_registry(out, skip_sign=True, no_governance_write=True, governance_mode_str="off")
        return out

    def _rows_of(self, out, table):
        conn = sqlite3.connect(str(out))
        conn.row_factory = sqlite3.Row
        try:
            return {row["id"]: dict(row) for row in conn.execute(f"SELECT * FROM {table}")}
        finally:
            conn.close()

    def game_rows(self, out):
        """Entries for other games, from game_catalog_items."""
        return self._rows_of(out, "game_catalog_items")

    def minecraft_rows(self, out):
        """Minecraft entries, from registry_items."""
        return self._rows_of(out, "registry_items")

    def assertRefused(self, *needles):
        """The compile must exit. The refusal, whether raised with its message or
        logged first (the Minecraft URL checks log then exit 1), must name each needle."""
        logged = []
        handler = logging.Handler(level=logging.ERROR)
        handler.emit = lambda record: logged.append(record.getMessage())
        compiler_logger = logging.getLogger("compiler")
        compiler_logger.addHandler(handler)
        try:
            with self.assertRaises(SystemExit) as caught:
                self.compile()
        finally:
            compiler_logger.removeHandler(handler)
        message = " ".join([str(caught.exception.code), *logged])
        for needle in needles:
            self.assertIn(needle, message)
        return message

    # -- valid entries -------------------------------------------------------

    def test_valid_github_and_direct_hash_entries_compile(self):
        self.skyrim_entry_at(_skyrim_github_entry())
        self.skyrim_entry_at(_skyrim_direct_entry())
        out = self.compile()
        rows = self.game_rows(out)

        github = rows["crash-logger"]
        self.assertEqual(github["game"], "skyrim-se")
        self.assertEqual(github["download_strategy"], "github_release")
        self.assertEqual(github["status"], "active")
        self.assertEqual(github["license_id"], "MIT")
        compat = json.loads(github["game_compatibility_json"])
        self.assertEqual(compat[0]["asset"], "CrashLogger-*.7z")
        self.assertEqual(compat[0]["requires"], [{"framework": "skse", "min_version": "2.2.6"}])
        self.assertEqual(
            json.loads(github["download_sources_json"]),
            [{"strategy": "github_release", "identifier": "example-author/crash-logger"}],
        )

        direct = rows["skyrim-archive-mod"]
        self.assertEqual(direct["game"], "skyrim-se")
        self.assertEqual(direct["download_strategy"], "direct_hash")
        self.assertNotIn("asset", json.loads(direct["game_compatibility_json"])[0])

    def test_other_game_entries_stay_out_of_registry_items(self):
        self.skyrim_entry_at(_skyrim_github_entry())
        out = self.compile()
        self.assertNotIn("crash-logger", self.minecraft_rows(out))
        conn = sqlite3.connect(str(out))
        try:
            columns = {row[1] for row in conn.execute("PRAGMA table_info(registry_items)")}
        finally:
            conn.close()
        self.assertNotIn("game", columns)
        self.assertNotIn("game_compatibility_json", columns)

    def test_archive_names_are_accepted_for_direct_hash(self):
        for index, name in enumerate(("Mod-1.0.7z", "Mod-1.0.zip", "Mod-1.0.rar")):
            self.skyrim_entry_at(
                _skyrim_direct_entry(item_id=f"archive-{index}", url=f"https://example.com/files/{name}")
            )
        rows = self.game_rows(self.compile())
        self.assertEqual({"archive-0", "archive-1", "archive-2"}, set(rows))

    def test_minecraft_entry_may_name_its_game(self):
        entry = _minecraft_direct_entry()
        entry["game"] = "minecraft"
        self.write("mods/minecraft-pinned-mod.json", entry)
        out = self.compile()
        self.assertIn("minecraft-pinned-mod", self.minecraft_rows(out))
        self.assertNotIn("minecraft-pinned-mod", self.game_rows(out))

    def test_compiled_schema_version_is_the_compiler_constant(self):
        self.skyrim_entry_at(_skyrim_github_entry())
        conn = sqlite3.connect(str(self.compile()))
        try:
            version = conn.execute("SELECT version FROM schema_version").fetchone()[0]
        finally:
            conn.close()
        self.assertEqual(version, _compile.SCHEMA_VERSION)
        # Schema 10: crash_signatures changed shape (format v2), and that is a
        # table older clients read, so the version moves with it.
        self.assertEqual(_compile.SCHEMA_VERSION, 10)

    # -- folder and game ----------------------------------------------------

    def test_an_entry_whose_game_disagrees_with_its_folder_is_refused(self):
        entry = _skyrim_github_entry()
        entry["game"] = "valheim"
        self.skyrim_entry_at(entry)
        self.assertRefused("crash-logger.json", '"game" must be', "skyrim-se")

    def test_a_folder_for_an_undeclared_game_is_refused(self):
        entry = _skyrim_github_entry()
        entry["game"] = "not-a-game"
        self.write("games/not-a-game/mods/crash-logger.json", entry)
        self.assertRefused("crash-logger.json", "not-a-game")

    def test_an_other_game_entry_outside_the_games_folder_is_refused(self):
        self.write("mods/crash-logger.json", _skyrim_github_entry())
        self.assertRefused("crash-logger.json", '"game" is', "registry/games/skyrim-se")

    def test_a_minecraft_folder_entry_may_not_carry_game_compatibility(self):
        entry = _minecraft_direct_entry()
        entry["game_compatibility"] = [{"stores": ["steam"], "game_versions": ["1.0"]}]
        self.write("mods/minecraft-pinned-mod.json", entry)
        self.assertRefused("minecraft-pinned-mod.json", '"game_compatibility"')

    def test_an_other_game_packs_folder_is_refused(self):
        self.write("games/skyrim-se/packs/crash-logger.json", _skyrim_github_entry())
        self.assertRefused("packs", "only mods entries")

    # -- compatibility ------------------------------------------------------

    def test_unknown_store_is_refused(self):
        entry = _skyrim_github_entry()
        entry["game_compatibility"][0]["stores"] = ["epic"]
        self.skyrim_entry_at(entry)
        self.assertRefused("crash-logger.json", "game_compatibility[0].stores", "'epic'")

    def test_unknown_framework_is_refused(self):
        entry = _skyrim_github_entry()
        entry["game_compatibility"][0]["requires"] = [{"framework": "nvse", "min_version": "1.0"}]
        self.skyrim_entry_at(entry)
        self.assertRefused("crash-logger.json", "requires", "'nvse'")

    def test_empty_arrays_are_refused(self):
        cases = {
            "game_compatibility": lambda e: e.update(game_compatibility=[]),
            "stores": lambda e: e["game_compatibility"][0].update(stores=[]),
            "game_versions": lambda e: e["game_compatibility"][0].update(game_versions=[]),
        }
        for field_name, break_entry in cases.items():
            with self.subTest(field=field_name):
                self.reset_registry()
                entry = _skyrim_github_entry()
                break_entry(entry)
                self.skyrim_entry_at(entry)
                self.assertRefused("crash-logger.json", field_name)

    def test_non_numeric_min_version_is_refused(self):
        entry = _skyrim_github_entry()
        entry["game_compatibility"][0]["requires"] = [{"framework": "skse", "min_version": "2.2.6b"}]
        self.skyrim_entry_at(entry)
        self.assertRefused("crash-logger.json", "min_version", "'2.2.6b'")

    def test_game_version_globs_must_cover_whole_components(self):
        for bad in ("1.6.11*", "1.6.1170.0-1", "1.6.1170.x", ""):
            with self.subTest(version=bad):
                self.reset_registry()
                entry = _skyrim_github_entry()
                entry["game_compatibility"][0]["game_versions"] = [bad]
                self.skyrim_entry_at(entry)
                self.assertRefused("crash-logger.json", "game_versions")

    def test_a_github_entry_needs_an_asset(self):
        entry = _skyrim_github_entry()
        del entry["game_compatibility"][0]["asset"]
        self.skyrim_entry_at(entry)
        self.assertRefused("crash-logger.json", "game_compatibility[0].asset", "required")

    def test_a_direct_hash_entry_may_not_name_an_asset(self):
        entry = _skyrim_direct_entry()
        entry["game_compatibility"][0]["asset"] = "Mod-*.zip"
        self.skyrim_entry_at(entry)
        self.assertRefused("skyrim-archive-mod.json", "game_compatibility[0].asset", "only for github_release")

    def test_unknown_compatibility_keys_are_refused(self):
        entry = _skyrim_github_entry()
        entry["game_compatibility"][0]["game_version"] = ["1.6.1170.0"]
        self.skyrim_entry_at(entry)
        self.assertRefused("crash-logger.json", "game_version")

    # -- Minecraft-only fields and strategies ---------------------------------

    def test_minecraft_only_fields_are_refused_on_other_game_entries(self):
        extras = {
            "compatible_versions": [{"mc_version": "1.21", "loader": "fabric", "mod_version": "1.0"}],
            "mod_dependencies": {"required": ["fabric-api"]},
            "package_signatures": ["com.example.mod"],
            "mod_jar_aliases": ["example"],
            "modrinth_id": "AAAAAAAA",
        }
        for field_name, value in extras.items():
            with self.subTest(field=field_name):
                self.reset_registry()
                entry = _skyrim_github_entry()
                entry[field_name] = value
                self.skyrim_entry_at(entry)
                self.assertRefused("crash-logger.json", f'"{field_name}"')

    def test_modrinth_strategy_is_refused_for_another_game(self):
        entry = _skyrim_github_entry()
        entry["download_strategy"] = "modrinth_id"
        entry["source_identifier"] = "AAAAAAAA"
        self.skyrim_entry_at(entry)
        self.assertRefused("crash-logger.json", "'modrinth_id'", "github_release or direct_hash")

    def test_a_github_identifier_must_be_owner_and_repo(self):
        entry = _skyrim_github_entry()
        entry["source_identifier"] = "just-a-name"
        self.skyrim_entry_at(entry)
        self.assertRefused("crash-logger.json", "owner/repo")

    def test_a_direct_hash_url_must_be_https(self):
        self.skyrim_entry_at(_skyrim_direct_entry(url="http://example.com/files/Mod-1.0.zip"))
        self.assertRefused("skyrim-archive-mod.json", "https://")

    def test_sha256_is_required_on_other_game_entries(self):
        entry = _skyrim_github_entry()
        entry["sha256"] = "not-a-hash"
        self.skyrim_entry_at(entry)
        self.assertRefused("crash-logger.json", "sha256")

    # -- download hashes and pins ----------------------------------------------

    def test_a_github_entry_for_another_game_compiles_without_sha256(self):
        entry = _skyrim_github_entry()
        del entry["sha256"]
        self.skyrim_entry_at(entry)
        out = self.compile()
        self.assertIsNone(self.game_rows(out)["crash-logger"]["sha256"])

    def test_a_direct_hash_entry_for_another_game_still_requires_sha256(self):
        entry = _skyrim_direct_entry()
        del entry["sha256"]
        self.skyrim_entry_at(entry)
        self.assertRefused("skyrim-archive-mod.json", "sha256", "required")

    def test_a_valid_pin_on_another_game_entry_compiles_and_is_stored(self):
        entry = _skyrim_github_entry()
        entry["download_sources"] = [
            {
                "strategy": "github_release",
                "identifier": "example-author/crash-logger",
                "pins": [{"tag": "v1.0", "asset": "CrashLogger-1.0.7z", "sha256": "D" * 64}],
            }
        ]
        self.skyrim_entry_at(entry)
        out = self.compile()
        sources = json.loads(self.game_rows(out)["crash-logger"]["download_sources_json"])
        self.assertEqual(
            sources[0]["pins"],
            [{"tag": "v1.0", "asset": "CrashLogger-1.0.7z", "sha256": "d" * 64}],
        )

    def test_a_malformed_pin_on_another_game_entry_is_refused(self):
        entry = _skyrim_github_entry()
        entry["download_sources"] = [
            {
                "strategy": "github_release",
                "identifier": "example-author/crash-logger",
                "pins": [{"tag": "v1.0", "asset": "CrashLogger-1.0.7z", "sha256": "short"}],
            }
        ]
        self.skyrim_entry_at(entry)
        self.assertRefused("crash-logger.json", "pins[0].sha256", "64 hex")

    # -- identity -----------------------------------------------------------

    def test_an_id_used_by_two_games_is_refused_naming_both_files(self):
        self.write("mods/shared-id.json", _minecraft_direct_entry("shared-id"))
        self.skyrim_entry_at(_skyrim_github_entry("shared-id"))
        message = self.assertRefused("Duplicate catalog id 'shared-id'", "shared-id.json")
        self.assertEqual(message.count("shared-id.json"), 2)

    def test_an_id_that_is_not_lowercase_is_refused(self):
        """Governance folds ids to lowercase, so Minecraft's `sodium` and a
        Skyrim `Sodium` would share votes. A catalog id is a lowercase slug
        (REGISTRY_CURATION_REFERENCE.md), and the refusal names the file."""
        for entry, where in (
            (_minecraft_direct_entry("Sodium"), "mods/Sodium.json"),
            (_skyrim_manual_entry("SkyUI"), "games/skyrim-se/mods/SkyUI.json"),
        ):
            with self.subTest(item_id=entry["id"]):
                self.reset_registry()
                self.write(where, entry)
                self.assertRefused(
                    where.rsplit("/", 1)[-1], repr(entry["id"]), "lowercase"
                )


class ManualLinkEntryTests(OtherGameEntryTests):
    """Entries whose file the player downloads themselves. Minecraft keeps its
    own strategies, so a manual_link page is for another game only."""

    def test_a_valid_manual_link_entry_compiles_and_keeps_its_page_and_hint(self):
        self.skyrim_entry_at(_skyrim_manual_entry())
        out = self.compile()
        row = self.game_rows(out)["address-library"]
        self.assertEqual(row["download_strategy"], "manual_link")
        self.assertEqual(
            row["source_identifier"],
            "https://www.nexusmods.com/skyrimspecialedition/mods/32444",
        )
        self.assertIsNone(row["sha256"])
        compat = json.loads(row["game_compatibility_json"])
        self.assertEqual(compat[0]["asset"], "*-32444-*.zip")
        self.assertEqual(
            compat[0]["download_hint"], "Main file: Address Library for SKSE Plugins"
        )
        self.assertEqual(
            json.loads(row["download_sources_json"]),
            [
                {
                    "strategy": "manual_link",
                    "identifier": "https://www.nexusmods.com/skyrimspecialedition/mods/32444",
                }
            ],
        )

    def test_a_manual_link_url_must_be_https_and_the_refusal_names_the_field(self):
        entry = _skyrim_manual_entry(url="http://www.nexusmods.com/skyrimspecialedition/mods/32444")
        self.skyrim_entry_at(entry)
        self.assertRefused("address-library.json", "source_identifier", "http://")

    def test_a_manual_link_entry_needs_an_asset(self):
        entry = _skyrim_manual_entry()
        del entry["game_compatibility"][0]["asset"]
        self.skyrim_entry_at(entry)
        self.assertRefused("address-library.json", "game_compatibility[0].asset", "required")

    def test_a_manual_link_entry_may_carry_pins_without_a_release_tag(self):
        entry = _skyrim_manual_entry()
        entry["download_sources"] = [
            {
                "strategy": "manual_link",
                "identifier": "https://www.nexusmods.com/skyrimspecialedition/mods/32444",
                "pins": [{"asset": "Address Library-32444-1.0-1700000000.zip", "sha256": "E" * 64}],
            }
        ]
        self.skyrim_entry_at(entry)
        out = self.compile()
        sources = json.loads(self.game_rows(out)["address-library"]["download_sources_json"])
        self.assertEqual(
            sources[0]["pins"],
            [{"asset": "Address Library-32444-1.0-1700000000.zip", "sha256": "e" * 64}],
        )

    def test_a_manual_link_may_only_be_the_last_fallback(self):
        entry = _skyrim_manual_entry()
        entry["download_sources"] = [
            {
                "strategy": "manual_link",
                "identifier": "https://www.nexusmods.com/skyrimspecialedition/mods/32444",
            },
            {"strategy": "github_release", "identifier": "example/address-library"},
        ]
        self.skyrim_entry_at(entry)
        self.assertRefused("address-library.json", "download_sources[0]", "last fallback")

    def test_a_manual_link_alone_is_the_entrys_only_source(self):
        entry = _skyrim_manual_entry()
        entry["download_sources"] = [
            {
                "strategy": "manual_link",
                "identifier": "https://www.nexusmods.com/skyrimspecialedition/mods/32444",
            }
        ]
        self.skyrim_entry_at(entry)
        out = self.compile()
        sources = json.loads(self.game_rows(out)["address-library"]["download_sources_json"])
        self.assertEqual([source["strategy"] for source in sources], ["manual_link"])

    def test_a_manual_link_fallback_after_a_github_source_compiles(self):
        entry = _skyrim_manual_entry()
        entry["download_strategy"] = "github_release"
        entry["source_identifier"] = "example/address-library"
        entry["download_sources"] = [
            {"strategy": "github_release", "identifier": "example/address-library"},
            {
                "strategy": "manual_link",
                "identifier": "https://www.nexusmods.com/skyrimspecialedition/mods/32444",
            },
        ]
        self.skyrim_entry_at(entry)
        out = self.compile()
        sources = json.loads(self.game_rows(out)["address-library"]["download_sources_json"])
        self.assertEqual([source["strategy"] for source in sources], ["github_release", "manual_link"])

    def test_minecraft_cannot_use_manual_link(self):
        entry = _minecraft_direct_entry("manual-in-minecraft")
        entry["download_strategy"] = "manual_link"
        entry["source_identifier"] = "https://example.com/files/mod-page"
        del entry["sha256"]
        self.write("mods/manual-in-minecraft.json", entry)
        self.assertRefused("manual-in-minecraft.json", "manual_link")

    def test_a_download_hint_must_be_one_short_line(self):
        for bad in ("", "line one\nline two", "x" * 201):
            with self.subTest(hint=bad):
                self.reset_registry()
                entry = _skyrim_manual_entry()
                entry["game_compatibility"][0]["download_hint"] = bad
                self.skyrim_entry_at(entry)
                self.assertRefused("address-library.json", "download_hint")

    def test_provides_framework_is_stored_and_must_be_declared(self):
        entry = _skyrim_manual_entry()
        entry["provides_framework"] = "skse"
        self.skyrim_entry_at(entry)
        out = self.compile()
        self.assertEqual(self.game_rows(out)["address-library"]["provides_framework"], "skse")

        self.reset_registry()
        bad = _skyrim_manual_entry("bad-provider")
        bad["provides_framework"] = "nvse"
        self.skyrim_entry_at(bad)
        self.assertRefused("bad-provider.json", "provides_framework", "'nvse'")

    # -- categories, the curator note and immunity ---------------------------

    def _table_rows(self, out, sql):
        conn = sqlite3.connect(str(out))
        conn.row_factory = sqlite3.Row
        try:
            return [dict(row) for row in conn.execute(sql)]
        finally:
            conn.close()

    def test_categories_curator_note_and_immunity_are_written(self):
        entry = _skyrim_manual_entry()
        entry["base_categories"] = ["interface", "utility"]
        entry["community_categories"] = ["essentials", "interface", "menus"]
        entry["curator_note"] = "Requires SKSE. Supports all Steam and GOG versions."
        entry["governance"] = {"immune": True}
        self.skyrim_entry_at(entry)
        row = self.game_rows(self.compile())["address-library"]

        # Base categories first, then community; the repeated `interface` keeps
        # its vetted marking and is not listed twice.
        self.assertEqual(
            json.loads(row["categories_json"]),
            [
                {"id": "interface", "community": False},
                {"id": "utility", "community": False},
                {"id": "essentials", "community": True},
                {"id": "menus", "community": True},
            ],
        )
        self.assertEqual(
            row["curator_note"], "Requires SKSE. Supports all Steam and GOG versions."
        )
        self.assertEqual(row["is_immune"], 1)
        self.assertEqual((row["upvotes"], row["downvotes"], row["net_score"]), (0, 0, 0))
        self.assertEqual(row["status"], "active")

    def test_an_entry_without_categories_or_a_note_keeps_the_defaults(self):
        self.skyrim_entry_at(_skyrim_manual_entry())
        row = self.game_rows(self.compile())["address-library"]
        self.assertEqual(json.loads(row["categories_json"]), [])
        self.assertIsNone(row["curator_note"])
        self.assertEqual(row["is_immune"], 0)

    def test_another_games_categories_stay_out_of_minecrafts_categories(self):
        """Minecraft's Browse lists every row of `categories` / `item_categories`,
        so another game's categories would arrive as Minecraft chips."""
        minecraft = _minecraft_direct_entry()
        minecraft["base_categories"] = ["performance"]
        minecraft["community_categories"] = ["fabric"]
        self.write("mods/minecraft-entry.json", minecraft)
        entry = _skyrim_manual_entry()
        entry["base_categories"] = ["interface"]
        entry["community_categories"] = ["essentials"]
        self.skyrim_entry_at(entry)
        out = self.compile()

        categories = {row["id"] for row in self._table_rows(out, "SELECT id FROM categories")}
        self.assertEqual(categories, {"performance", "fabric"})
        links = {
            row["category_id"]
            for row in self._table_rows(out, "SELECT category_id FROM item_categories")
        }
        self.assertEqual(links, {"performance", "fabric"})
        # The entry still carries them, in its own column.
        self.assertEqual(
            json.loads(self.game_rows(out)["address-library"]["categories_json"]),
            [
                {"id": "interface", "community": False},
                {"id": "essentials", "community": True},
            ],
        )


class OtherGameGovernanceTests(unittest.TestCase):
    """Governance governs another game's entries exactly as it governs
    Minecraft's: the pipeline sees them, their counts and status land in
    game_catalog_items, and governance_summary carries their vote issue
    (MASTER_SPEC §26.8). Every GitHub read is a fake; nothing goes online."""

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.registry = self.tmp / "registry"
        self.registry.mkdir()
        write_empty_known_conflicts(self.registry)
        (self.registry / "governance" / "vote_issues.json").write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "items": {
                        "sodium": {"issue_number": 4},
                        "skse": {"issue_number": 45},
                        "skyui": {"issue_number": 47},
                    },
                }
            ),
            encoding="utf-8",
        )
        (self.registry / "governance" / "quarantine_decisions.json").write_text(
            json.dumps({"schema_version": 1, "decisions": []}),
            encoding="utf-8",
        )
        self.package = self.tmp / "package.json"
        self.package.write_text(json.dumps(FIXTURE_PACKAGE), encoding="utf-8")
        patches = [
            mock.patch.object(_compile, "REGISTRY_DIR", self.registry),
            mock.patch.object(_compile, "game_package_paths", lambda: [self.package]),
            mock.patch.object(_compile, "_hydrate_modrinth_metadata", lambda items: None),
            mock.patch.object(_compile, "_hydrate_modrinth_versions", lambda items: None),
            mock.patch.object(_compile, "_hydrate_version_changelogs", lambda items: []),
            mock.patch.object(_compile, "_load_github_token", lambda: "token"),
            mock.patch.object(_compile, "_load_poll_blacklist", lambda **kwargs: set()),
            mock.patch.object(
                _compile, "manifest_date_added", lambda path: "2026-01-01T00:00:00+00:00"
            ),
        ]
        for patch in patches:
            patch.start()
            self.addCleanup(patch.stop)

        created = datetime.now(timezone.utc).isoformat()

        def issue(number):
            return {
                "number": number,
                "user": {"login": "reporter"},
                "body": "",
                "labels": [{"name": "registry-vote"}],
                "created_at": created,
            }

        def reaction(reaction_id, login, content):
            return {
                "id": reaction_id,
                "user": {"login": login},
                "content": content,
                "created_at": created,
            }

        voters = [f"voter{i}" for i in range(5)]
        _governance.INJECTED_FETCH_ISSUES = lambda owner, repo, token: [
            issue(4),
            issue(45),
            issue(47),
        ]
        _governance.INJECTED_FETCH_REACTIONS = lambda owner, repo, number, token: {
            4: [reaction(1, "upvoter", "+1")],
            45: [
                reaction(20, "upvoter", "+1"),
                reaction(21, "upvoter2", "+1"),
                reaction(22, "voter0", "-1"),
            ],
            # Sandbox policy flags this raid, and a flagged raid holds its
            # reactions back and puts the entry under review.
            47: [reaction(100 + i, login, "-1") for i, login in enumerate(voters)],
        }[number]
        _governance.INJECTED_USER_PROFILES = {
            login: {
                "login": login,
                "created_at": (
                    datetime.now(timezone.utc) - timedelta(days=100)
                ).isoformat(),
            }
            for login in voters + ["upvoter", "upvoter2"]
        }
        self.addCleanup(self._clear_seams)

    def _clear_seams(self):
        _governance.INJECTED_FETCH_ISSUES = None
        _governance.INJECTED_FETCH_REACTIONS = None
        _governance.INJECTED_USER_PROFILES = None

    def write(self, rel, data):
        path = self.registry / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(data), encoding="utf-8")
        return path

    def compile(self):
        out = self.tmp / "out" / "registry.db"
        _compile.compile_registry(
            out,
            skip_sign=True,
            no_governance_write=True,
            governance_mode_str="read-only",
            governance_policy_str="sandbox",
            governance_repo_cli="owner/repo",
        )
        return out

    def rows(self, out, table):
        conn = sqlite3.connect(str(out))
        conn.row_factory = sqlite3.Row
        try:
            return {row["item_id" if table == "governance_summary" else "id"]: dict(row)
                    for row in conn.execute(f"SELECT * FROM {table}")}
        finally:
            conn.close()

    def test_a_governed_entry_of_another_game_gets_its_counts_and_status(self):
        minecraft = _minecraft_direct_entry("sodium")
        minecraft["base_categories"] = ["performance"]
        self.write("mods/sodium.json", minecraft)
        self.write("games/skyrim-se/mods/skse.json", _skyrim_manual_entry("skse"))
        self.write("games/skyrim-se/mods/skyui.json", _skyrim_manual_entry("skyui"))
        out = self.compile()

        counts = self.rows(out, "game_catalog_items")["skse"]
        self.assertEqual((counts["upvotes"], counts["downvotes"]), (2, 1))
        self.assertEqual(counts["net_score"], 1)
        self.assertEqual(counts["status"], "active")
        raided = self.rows(out, "game_catalog_items")["skyui"]
        self.assertEqual(raided["status"], "under_review")
        # The vote issue is on the summary row, which is where voting reads it.
        summaries = self.rows(out, "governance_summary")
        self.assertEqual(summaries["skse"]["vote_issue_number"], 45)
        self.assertEqual(summaries["skyui"]["vote_issue_number"], 47)

        # Minecraft's entry is governed as it always was.
        sodium = self.rows(out, "registry_items")["sodium"]
        self.assertEqual(sodium["upvotes"], 1)
        self.assertEqual(sodium["status"], "active")
        self.assertEqual(summaries["sodium"]["vote_issue_number"], 4)

    def test_an_entry_no_vote_issue_is_mapped_to_carries_issue_zero(self):
        """The compiler writes 0 for an entry `vote_issues.json` does not map
        to, and core reads that as no issue at all. Pinned here because it is
        the input to that normalization."""
        (self.registry / "governance" / "vote_issues.json").write_text(
            json.dumps(
                {"schema_version": 1, "items": {"sodium": {"issue_number": 4}}}
            ),
            encoding="utf-8",
        )
        self.write("mods/sodium.json", _minecraft_direct_entry("sodium"))
        self.write("games/skyrim-se/mods/skyui.json", _skyrim_manual_entry("skyui"))
        out = self.compile()

        self.assertEqual(
            self.rows(out, "governance_summary")["skyui"]["vote_issue_number"], 0
        )
        skyui = self.rows(out, "game_catalog_items")["skyui"]
        self.assertEqual(skyui["status"], "active")
        self.assertEqual((skyui["upvotes"], skyui["downvotes"]), (0, 0))


class RealSkyrimPackageEntryTests(unittest.TestCase):
    """The brief's SKSE example compiles against the real Skyrim package, which
    declares SKSE (MASTER_SPEC §26.8). Nothing here patches the game packages."""

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.registry = self.tmp / "registry"
        self.registry.mkdir()
        write_empty_known_conflicts(self.registry)
        patches = [
            mock.patch.object(_compile, "REGISTRY_DIR", self.registry),
            mock.patch.object(_compile, "_hydrate_modrinth_metadata", lambda items: None),
            mock.patch.object(_compile, "_hydrate_modrinth_versions", lambda items: None),
            mock.patch.object(_compile, "_hydrate_version_changelogs", lambda items: []),
            mock.patch.object(_compile, "_load_github_token", lambda: None),
            mock.patch.object(
                _compile, "manifest_date_added", lambda path: "2026-01-01T00:00:00+00:00"
            ),
        ]
        for patch in patches:
            patch.start()
            self.addCleanup(patch.stop)

    def write_entry(self, data):
        path = self.registry / "games" / "skyrim-se" / "mods" / f"{data['id']}.json"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(data), encoding="utf-8")

    def compile_rows(self):
        out = self.tmp / "out" / "registry.db"
        _compile.compile_registry(out, skip_sign=True, no_governance_write=True, governance_mode_str="off")
        conn = sqlite3.connect(str(out))
        conn.row_factory = sqlite3.Row
        try:
            return {row["id"]: dict(row) for row in conn.execute("SELECT * FROM game_catalog_items")}
        finally:
            conn.close()

    def test_the_real_package_declares_skse(self):
        declared = _compile.load_game_declarations()
        self.assertIn("skse", declared["skyrim-se"].frameworks)

    def test_the_brief_example_compiles_against_the_real_package(self):
        self.write_entry(_skyrim_github_entry())
        rows = self.compile_rows()
        compat = json.loads(rows["crash-logger"]["game_compatibility_json"])
        self.assertEqual(compat[0]["requires"], [{"framework": "skse", "min_version": "2.2.6"}])
        self.assertEqual(compat[0]["stores"], ["steam", "gog"])

    def test_an_undeclared_framework_is_still_refused_against_the_real_package(self):
        entry = _skyrim_github_entry()
        entry["game_compatibility"][0]["requires"] = [{"framework": "nvse", "min_version": "1.0"}]
        self.write_entry(entry)
        with self.assertRaises(SystemExit) as caught:
            self.compile_rows()
        self.assertIn("'nvse'", str(caught.exception.code))


class DownloadHashPolicyTests(unittest.TestCase):
    """The manifest sha256 is required only where a pinned source needs it, and
    curator pins validate. Covers Minecraft entries; other games are in
    OtherGameEntryTests."""

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.manifest = self.tmp / "item.json"
        self.manifest.write_text("{}", encoding="utf-8")
        patch = mock.patch.object(
            _compile, "manifest_date_added", lambda path: "2026-01-01T00:00:00+00:00"
        )
        patch.start()
        self.addCleanup(patch.stop)
        self.conn = sqlite3.connect(":memory:")
        self.addCleanup(self.conn.close)
        _compile.create_tables(self.conn)

    def _github_item(self, **overrides):
        item = {
            "id": "xaeros-minimap",
            "name": "Xaero's Minimap",
            "content_type": "mod",
            "download_strategy": "github_release",
            "source_identifier": "owner/repo",
            "compatible_versions": [
                {"mc_version": "1.21", "loader": "fabric", "mod_version": "1.2.0"},
            ],
        }
        item.update(overrides)
        return item

    def _insert(self, item):
        _compile.insert_registry_item(self.conn, item, self.manifest)
        return self.conn.execute(
            "SELECT sha256, download_sources_json FROM registry_items WHERE id = ?",
            (item["id"],),
        ).fetchone()

    def test_a_github_release_entry_compiles_without_sha256(self):
        sha256, _ = self._insert(self._github_item())
        self.assertIsNone(sha256)

    def test_a_modrinth_entry_compiles_without_sha256(self):
        item = self._github_item(download_strategy="modrinth_id", source_identifier="AANobbMI")
        sha256, _ = self._insert(item)
        self.assertIsNone(sha256)

    def test_a_github_entry_that_states_a_sha256_keeps_it(self):
        sha256, _ = self._insert(self._github_item(sha256="a" * 64))
        self.assertEqual(sha256, "a" * 64)

    def test_a_malformed_sha256_is_refused_even_though_it_is_optional(self):
        with self.assertRaises(SystemExit):
            self._insert(self._github_item(sha256="not-a-hash"))

    def test_direct_hash_still_requires_sha256(self):
        item = _minecraft_direct_entry("direct-no-hash")
        del item["sha256"]
        with self.assertRaises(SystemExit):
            self._insert(item)

    def test_a_pinned_fallback_source_requires_sha256_even_on_a_github_primary(self):
        item = self._github_item(
            download_sources=[
                {"strategy": "github_release", "identifier": "owner/repo"},
                {"strategy": "direct_hash", "identifier": "https://example.com/files/mod-1.2.0.jar"},
            ],
        )
        with self.assertRaises(SystemExit):
            self._insert(item)
        item["sha256"] = "b" * 64
        sha256, _ = self._insert(item)
        self.assertEqual(sha256, "b" * 64)

    def test_a_valid_pin_is_kept_in_download_sources(self):
        pin = {"tag": "v1.2.0", "asset": "xaeros-1.2.0.jar", "sha256": "C" * 64}
        item = self._github_item(
            download_sources=[{"strategy": "github_release", "identifier": "owner/repo", "pins": [pin]}],
        )
        _, sources_json = self._insert(item)
        sources = json.loads(sources_json)
        self.assertEqual(
            sources[0]["pins"],
            [{"tag": "v1.2.0", "asset": "xaeros-1.2.0.jar", "sha256": "c" * 64}],
            "pins are stored in canonical (lowercase) form",
        )

    def test_a_source_without_pins_stores_no_pins_key(self):
        _, sources_json = self._insert(self._github_item())
        self.assertNotIn("pins", json.loads(sources_json)[0])

    def test_malformed_pins_are_refused(self):
        good = {"tag": "v1.2.0", "asset": "xaeros-1.2.0.jar", "sha256": "c" * 64}
        bad_pins = {
            "empty tag": {**good, "tag": " "},
            "empty asset": {**good, "asset": ""},
            "asset with a path": {**good, "asset": "dir/xaeros.jar"},
            "short sha256": {**good, "sha256": "c" * 63},
            "non-hex sha256": {**good, "sha256": "z" * 64},
            "unknown key": {**good, "size": 10},
            "missing sha256": {"tag": "v1.2.0", "asset": "xaeros-1.2.0.jar"},
        }
        for label, pin in bad_pins.items():
            with self.subTest(pin=label):
                item = self._github_item(
                    download_sources=[
                        {"strategy": "github_release", "identifier": "owner/repo", "pins": [pin]},
                    ],
                )
                with self.assertRaises(SystemExit):
                    self._insert(item)

    def test_a_pin_repeated_for_the_same_release_file_is_refused(self):
        pin = {"tag": "v1.2.0", "asset": "xaeros-1.2.0.jar", "sha256": "c" * 64}
        item = self._github_item(
            download_sources=[
                {"strategy": "github_release", "identifier": "owner/repo", "pins": [pin, dict(pin)]},
            ],
        )
        with self.assertRaises(SystemExit):
            self._insert(item)

    def test_pins_are_only_for_github_release_sources(self):
        item = _minecraft_direct_entry("direct-with-pin")
        del item["sha256"]
        item["download_sources"] = [
            {
                "strategy": "direct_hash",
                "identifier": "https://example.com/files/pinned-1.0.0.jar",
                "pins": [{"tag": "v1", "asset": "pinned-1.0.0.jar", "sha256": "c" * 64}],
            },
        ]
        with self.assertRaises(SystemExit):
            normalize_download_sources_for_test(item)

    def test_the_live_manifests_that_state_a_sha256_still_normalize(self):
        registry = Path(_compile.REGISTRY_DIR) / "mods"
        manifests = sorted(registry.glob("*.json"))
        self.assertTrue(manifests, "the live registry has mod manifests")
        for path in manifests:
            with self.subTest(manifest=path.name):
                item = json.loads(path.read_text(encoding="utf-8"))
                if item.get("archived") or item.get("status") == "archived":
                    continue
                sources = _compile.normalize_download_sources(item)
                _compile.require_manifest_sha256(item["id"], sources, item.get("sha256"))


def normalize_download_sources_for_test(item):
    return _compile.normalize_download_sources(item)


class TestNormalizeCuratorWarning(unittest.TestCase):
    """Tests for normalize_curator_warning.

    The warning is the curator's own plain-text caution shown before an
    install. A manifest that states it in the wrong shape must fail the build
    rather than publish a warning that the launcher cannot read.
    """

    def test_absent_is_none(self):
        self.assertIsNone(_compile.normalize_curator_warning({"id": "mod"}))

    def test_null_is_none(self):
        self.assertIsNone(_compile.normalize_curator_warning({"curator_warning": None}))

    def test_empty_and_whitespace_only_are_none(self):
        for raw in ("", "   ", "\t\n"):
            with self.subTest(raw=raw):
                self.assertIsNone(_compile.normalize_curator_warning({"curator_warning": raw}))

    def test_text_is_trimmed(self):
        item = {"curator_warning": "  Do not use X with this mod.  \n"}
        self.assertEqual(_compile.normalize_curator_warning(item), "Do not use X with this mod.")

    def test_text_is_kept_as_plain_text(self):
        raw = "Use **Iris** instead of <b>OptiFine</b>."
        self.assertEqual(_compile.normalize_curator_warning({"curator_warning": raw}), raw)

    def test_non_string_rejected(self):
        for raw in (7, True, ["a"], {"text": "a"}):
            with self.subTest(raw=raw):
                with self.assertRaises(SystemExit):
                    _compile.normalize_curator_warning({"curator_warning": raw})

    def test_length_at_the_cap_is_accepted(self):
        raw = "a" * _compile.CURATOR_WARNING_MAX_CHARS
        self.assertEqual(_compile.normalize_curator_warning({"curator_warning": raw}), raw)

    def test_length_over_the_cap_is_rejected(self):
        raw = "a" * (_compile.CURATOR_WARNING_MAX_CHARS + 1)
        with self.assertRaises(SystemExit):
            _compile.normalize_curator_warning({"id": "too-long", "curator_warning": raw})

    def test_padding_does_not_count_toward_the_cap(self):
        # The cap is on the text the banner shows, so surrounding whitespace is free.
        raw = "  " + "a" * _compile.CURATOR_WARNING_MAX_CHARS + "  \n"
        self.assertEqual(
            _compile.normalize_curator_warning({"curator_warning": raw}),
            "a" * _compile.CURATOR_WARNING_MAX_CHARS,
        )


class OfficialPluginTests(unittest.TestCase):
    """registry/official-plugins/<id>.json compiles into the official_plugins table, and every
    malformed entry stops the compile with a message naming the file and the field."""

    EXAMPLE = Path(__file__).resolve().parent.parent / "examples" / "official-plugins" / "acme.fixture.json"

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.registry = self.tmp / "registry"
        self.registry.mkdir()
        write_empty_known_conflicts(self.registry)
        patches = [
            mock.patch.object(_compile, "REGISTRY_DIR", self.registry),
            mock.patch.object(_compile, "_hydrate_modrinth_metadata", lambda items: None),
            mock.patch.object(_compile, "_hydrate_modrinth_versions", lambda items: None),
            mock.patch.object(_compile, "_hydrate_version_changelogs", lambda items: []),
            mock.patch.object(_compile, "_load_github_token", lambda: None),
            mock.patch.object(
                _compile, "manifest_date_added", lambda path: "2026-01-01T00:00:00+00:00"
            ),
        ]
        for patch in patches:
            patch.start()
            self.addCleanup(patch.stop)

    def entry(self):
        return json.loads(self.EXAMPLE.read_text(encoding="utf-8"))

    def write(self, data, name=None):
        path = self.registry / "official-plugins" / (name or f"{data['id']}.json")
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(data), encoding="utf-8")
        return path

    def compile(self, official_fetcher=None):
        out = self.tmp / "out" / "registry.db"
        _compile.compile_registry(
            out,
            skip_sign=True,
            no_governance_write=True,
            governance_mode_str="off",
            official_fetcher=official_fetcher,
        )
        return out

    def rows(self, out):
        conn = sqlite3.connect(str(out))
        conn.row_factory = sqlite3.Row
        try:
            return [dict(r) for r in conn.execute("SELECT * FROM official_plugins ORDER BY version")]
        finally:
            conn.close()

    def assertRefused(self, *needles):
        with self.assertRaises(SystemExit) as caught:
            self.compile()
        message = str(caught.exception.code)
        for needle in needles:
            self.assertIn(needle, message)

    def test_the_example_entry_compiles_to_a_current_and_a_previous_row(self):
        self.write(self.entry())
        rows = self.rows(self.compile())
        self.assertEqual([r["version"] for r in rows], ["1.0.0", "1.1.0"])
        by_version = {r["version"]: r for r in rows}
        self.assertEqual(by_version["1.1.0"]["channel"], "current")
        self.assertEqual(by_version["1.0.0"]["channel"], "previous")
        current = by_version["1.1.0"]
        self.assertEqual(current["plugin_id"], "acme.fixture")
        self.assertEqual(current["name"], "Acme Fixture")
        self.assertEqual(json.loads(current["game_ids_json"]), ["fixture-game"])
        self.assertEqual(current["package_url"], "https://plugins.example.org/acme.fixture-1.1.0.zip")
        self.assertEqual(current["package_sha256"], "1" * 64)
        self.assertEqual(current["package_tree_sha256"], "3" * 64)
        self.assertEqual(by_version["1.0.0"]["package_tree_sha256"], "4" * 64)
        self.assertEqual(current["package_size"], 4096)
        self.assertEqual(current["min_agora_version"], "0.1.0")

    def test_an_official_package_must_match_its_pinned_bytes(self):
        payload = b"acme fixture package"
        digest = hashlib.sha256(payload).hexdigest()
        data = self.entry()
        del data["previous"]
        data["current"]["sha256"] = digest
        data["current"]["size"] = len(payload)
        self.write(data)

        # A fetcher that serves the pinned bytes lets the entry through.
        rows = self.rows(self.compile(official_fetcher=lambda url: payload))
        self.assertEqual(rows[0]["package_sha256"], digest)

        with self.assertRaises(SystemExit) as caught:
            self.compile(official_fetcher=lambda url: payload.upper())
        self.assertIn("current.sha256", str(caught.exception.code))

        data["current"]["size"] = len(payload) + 1
        self.write(data)
        with self.assertRaises(SystemExit) as caught:
            self.compile(official_fetcher=lambda url: payload)
        self.assertIn("current.size", str(caught.exception.code))

    def test_a_missing_official_package_leaves_the_entry_out_with_a_warning(self):
        payload = b"acme fixture package"
        data = self.entry()
        del data["previous"]
        data["current"]["sha256"] = hashlib.sha256(payload).hexdigest()
        data["current"]["size"] = len(payload)
        self.write(data)

        def missing(url):
            raise OSError("404")

        with self.assertLogs(_compile.logger, level="WARNING") as logs:
            rows = self.rows(self.compile(official_fetcher=missing))
        self.assertEqual(rows, [])
        self.assertIn("left out of the catalog", "\n".join(logs.output))

        # In Actions the same message is a workflow annotation, so the run shows it as a warning.
        printed = io.StringIO()
        with mock.patch.dict(os.environ, {"GITHUB_ACTIONS": "true"}), contextlib.redirect_stdout(printed):
            self.compile(official_fetcher=missing)
        self.assertIn("::warning::", printed.getvalue())
        self.assertIn("left out of the catalog", printed.getvalue())

    def test_an_additive_table_does_not_hide_the_schema_version(self):
        self.write(self.entry())
        out = self.compile()
        conn = sqlite3.connect(str(out))
        try:
            version = conn.execute("SELECT MAX(version) FROM schema_version").fetchone()[0]
            tables = {r[0] for r in conn.execute("SELECT name FROM sqlite_master WHERE type='table'")}
        finally:
            conn.close()
        self.assertEqual(version, _compile.SCHEMA_VERSION)
        # Everything an older client reads is still there; the new table is purely additive.
        self.assertIn("registry_items", tables)
        self.assertIn("game_catalog_items", tables)
        self.assertIn("official_plugins", tables)

    def test_no_official_plugins_folder_compiles_to_an_empty_table(self):
        self.assertEqual(self.rows(self.compile()), [])

    def test_previous_is_optional(self):
        data = self.entry()
        del data["previous"]
        self.write(data)
        self.assertEqual([r["channel"] for r in self.rows(self.compile())], ["current"])

    def test_a_non_https_url_is_refused(self):
        for bad in [
            "http://plugins.example.org/a.zip",
            "ftp://plugins.example.org/a.zip",
            "https://user:pw@plugins.example.org/a.zip",
            "https://plugins.example.org:8443/a.zip",
            "plugins.example.org/a.zip",
            "https://",
            "https://plugins.example.org/a b.zip",
            "",
        ]:
            with self.subTest(url=bad):
                data = self.entry()
                data["current"]["package_url"] = bad
                self.write(data)
                self.assertRefused("current.package_url", "acme.fixture.json")

    def test_a_malformed_hash_is_refused(self):
        for bad in ["", "abc", "1" * 63, "1" * 65, "G" * 64, "A" * 64, None, 5]:
            with self.subTest(sha256=bad):
                data = self.entry()
                data["previous"]["sha256"] = bad
                self.write(data)
                self.assertRefused("previous.sha256")

    def test_a_missing_or_malformed_tree_digest_is_refused(self):
        for bad in ["", "abc", "3" * 63, "3" * 65, "G" * 64, "A" * 64, None, 5]:
            with self.subTest(tree_sha256=bad):
                data = self.entry()
                data["current"]["tree_sha256"] = bad
                self.write(data)
                self.assertRefused("current.tree_sha256")
        data = self.entry()
        del data["previous"]["tree_sha256"]
        self.write(data)
        self.assertRefused("missing", "tree_sha256")

    def test_a_bad_size_is_refused(self):
        for bad in [0, -1, 64 * 1024 * 1024 + 1, 1.5, "10", True, None]:
            with self.subTest(size=bad):
                data = self.entry()
                data["current"]["size"] = bad
                self.write(data)
                self.assertRefused("current.size")

    def test_ids_must_be_lowercase_publisher_dot_plugin_and_match_the_file(self):
        for bad in ["", "acme", "Acme.Fixture", "acme.fixture ", "../x.y", "acme..fixture", "-a.b", "a.b-"]:
            with self.subTest(id=bad):
                data = self.entry()
                data["id"] = bad
                self.write(data, name="acme.fixture.json")
                self.assertRefused("id must be")
        data = self.entry()
        data["id"] = "acme.other"
        self.write(data, name="acme.fixture.json")
        self.assertRefused("file name must be the plugin id")

    def test_versions_must_be_semver_and_previous_must_differ(self):
        data = self.entry()
        data["current"]["version"] = "latest"
        self.write(data)
        self.assertRefused("current.version")
        data = self.entry()
        data["previous"]["version"] = data["current"]["version"]
        self.write(data)
        self.assertRefused("previous must be a different version")
        data = self.entry()
        data["min_agora_version"] = "newest"
        self.write(data)
        self.assertRefused("min_agora_version")

    def test_unknown_missing_and_stray_fields_are_refused(self):
        data = self.entry()
        data["official"] = True
        self.write(data)
        self.assertRefused("unknown field", "official")
        data = self.entry()
        del data["current"]["size"]
        self.write(data)
        self.assertRefused("missing", "size")
        self.write(self.entry())
        (self.registry / "official-plugins" / "notes.txt").write_text("x", encoding="utf-8")
        self.assertRefused("official-plugins/<plugin-id>.json")

    def test_a_malformed_file_is_refused_not_skipped(self):
        path = self.registry / "official-plugins" / "acme.fixture.json"
        path.parent.mkdir(parents=True)
        path.write_text("{ not json", encoding="utf-8")
        self.assertRefused("acme.fixture.json", "cannot read")

    def test_archived_entries_are_skipped_like_everywhere_else(self):
        data = self.entry()
        path = self.registry / "official-plugins" / "archived" / "acme.fixture.json"
        path.parent.mkdir(parents=True)
        path.write_text(json.dumps(data), encoding="utf-8")
        self.assertEqual(self.rows(self.compile()), [])


class OfficialPluginDigestTests(unittest.TestCase):
    """scripts/official_plugin_digest.py computes the tree digest the signed entry pins. The app
    computes it too (official.rs), so a shared vector keeps the two in step."""

    # The same two files, hashed by tree_digest and zip_tree_digest in
    # crates/agora-core/src/plugins/official.rs (test `the_tree_digest_matches_the_python_script`).
    GOLDEN = "edf96c2334a03f422f09963524f136c27b969682ebead88f3d40865741d830a8"

    def setUp(self):
        scripts = str(Path(__file__).resolve().parent.parent / "scripts")
        sys.path.insert(0, scripts)
        self.addCleanup(sys.path.remove, scripts)
        import official_plugin_digest

        self.digest = official_plugin_digest

    def make_zip(self, entries):
        import io
        import zipfile

        buffer = io.BytesIO()
        with zipfile.ZipFile(buffer, "w") as archive:
            for name, data in entries:
                archive.writestr(name, data)
        return buffer.getvalue()

    def test_the_shared_vector(self):
        files = {"agora-plugin.json": b"{}", "games/package.json": b"[]"}
        self.assertEqual(self.digest.tree_digest(files), self.GOLDEN)

    def test_a_zip_and_a_folder_of_the_same_files_agree(self):
        data = self.make_zip([("agora-plugin.json", b"{}"), ("games/package.json", b"[]")])
        self.assertEqual(self.digest.tree_digest(self.digest.files_of_zip(data)), self.GOLDEN)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "games").mkdir()
            (root / "agora-plugin.json").write_bytes(b"{}")
            (root / "games" / "package.json").write_bytes(b"[]")
            self.assertEqual(self.digest.describe(root)["tree_sha256"], self.GOLDEN)

    def test_backslash_and_dot_segments_unpack_to_the_same_path(self):
        data = self.make_zip([("./agora-plugin.json", b"{}"), ("games\\package.json", b"[]")])
        self.assertEqual(self.digest.tree_digest(self.digest.files_of_zip(data)), self.GOLDEN)

    def test_any_change_moves_the_digest(self):
        base = {"a.json": b"1", "d/b.json": b"2"}
        digest = self.digest.tree_digest(base)
        self.assertNotEqual(digest, self.digest.tree_digest({**base, "a.json": b"3"}))
        self.assertNotEqual(digest, self.digest.tree_digest({**base, "c.json": b""}))
        self.assertNotEqual(
            digest, self.digest.tree_digest({"a.json": b"1", "e/b.json": b"2"})
        )

    def test_a_later_duplicate_entry_wins_as_unpacking_does(self):
        data = self.make_zip([("a.json", b"old"), ("a.json", b"new")])
        self.assertEqual(self.digest.files_of_zip(data), {"a.json": b"new"})

    def test_hostile_entry_names_are_refused(self):
        for bad in ["../x", "a/../../x", "/etc/passwd", "C:/x", "a/b:c", ""]:
            with self.subTest(name=bad):
                with self.assertRaises(SystemExit):
                    self.digest.files_of_zip(self.make_zip([(bad, b"x")]))

    def test_describe_reports_the_zip_hash_and_size(self):
        import hashlib

        data = self.make_zip([("agora-plugin.json", b"{}"), ("games/package.json", b"[]")])
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "p.zip"
            path.write_bytes(data)
            described = self.digest.describe(path)
        self.assertEqual(described["sha256"], hashlib.sha256(data).hexdigest())
        self.assertEqual(described["size"], len(data))
        self.assertEqual(described["tree_sha256"], self.GOLDEN)


class AuditLogTests(unittest.TestCase):
    """The audit log is append-only: unreadable files stop the compile."""

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)

    def test_missing_log_starts_empty(self):
        data = _compile._read_audit_log(self.tmp / "audit_log.json")
        self.assertEqual(data, {"log_format_version": 1, "entries": []})

    def test_corrupt_log_is_refused_not_reset(self):
        path = self.tmp / "audit_log.json"
        path.write_text("{not json", encoding="utf-8")
        with self.assertRaises(ValueError):
            _compile._read_audit_log(path)
        self.assertEqual(path.read_text(encoding="utf-8"), "{not json")

    def test_log_without_entries_list_is_refused(self):
        path = self.tmp / "audit_log.json"
        path.write_text('{"entries": {}}', encoding="utf-8")
        with self.assertRaises(ValueError):
            _compile._read_audit_log(path)

    def test_atomic_write_leaves_no_temp_file(self):
        path = self.tmp / "audit_log.json"
        _compile._write_json_atomic(path, {"entries": [1]})
        self.assertEqual(json.loads(path.read_text(encoding="utf-8")), {"entries": [1]})
        self.assertEqual([p.name for p in self.tmp.iterdir()], ["audit_log.json"])

    def test_governance_events_become_audit_rows(self):
        state = self.tmp / "governance-state.json"
        state.write_text(json.dumps({"schema_version": 1, "events": [
            {"event_id": "e1", "item_id": "sodium", "event_type": "vote_surge",
             "status": "pending", "detected_at": "2026-11-01T00:00:00+00:00",
             "affected_reactions": [1, 2, 3]},
            {"event_id": "e2", "item_id": "iris"},
        ]}), encoding="utf-8")
        rows = _compile._governance_event_audit_rows(state)
        self.assertEqual(len(rows), 1)
        self.assertEqual(rows[0][0], "2026-11-01T00:00:00+00:00")
        self.assertEqual(rows[0][1], "vote_surge")
        self.assertIn("sodium: pending, 3 reaction(s)", rows[0][2])
        self.assertEqual(_compile._governance_event_audit_rows(None), [])


class KitsReviewTests(unittest.TestCase):
    """Adversarial review tests for pack_role: "kit" manifest validation."""

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.registry = self.tmp / "registry"
        self.registry.mkdir()
        write_empty_known_conflicts(self.registry)
        patches = [
            mock.patch.object(_compile, "REGISTRY_DIR", self.registry),
            mock.patch.object(_compile, "_hydrate_modrinth_metadata", lambda items: None),
            mock.patch.object(_compile, "_hydrate_modrinth_versions", lambda items: None),
            mock.patch.object(_compile, "_hydrate_version_changelogs", lambda items: []),
            mock.patch.object(_compile, "_load_github_token", lambda: None),
            mock.patch.object(
                _compile, "manifest_date_added", lambda path: "2026-01-01T00:00:00+00:00"
            ),
        ]
        for patch in patches:
            patch.start()
            self.addCleanup(patch.stop)
        sodium = {
            "id": "sodium",
            "name": "Sodium",
            "content_type": "mod",
            "download_strategy": "github_release",
            "source_identifier": "CaffeineMC/sodium",
        }
        mod_path = self.registry / "mods" / "sodium.json"
        mod_path.parent.mkdir(parents=True, exist_ok=True)
        mod_path.write_text(json.dumps(sodium), encoding="utf-8")

    def compile_manifest(self, rel, data):
        path = self.registry / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(data), encoding="utf-8")
        out = self.tmp / "out" / "registry.db"
        _compile.compile_registry(
            out, skip_sign=True, no_governance_write=True, governance_mode_str="off"
        )

    def test_technic_pack_cannot_carry_kit_role(self):
        manifest = {
            "id": "technic-kit",
            "name": "Technic Kit",
            "content_type": "pack",
            "pack_role": "kit",
            "download_strategy": "technic_pack",
            "source_identifier": "https://example.com/packs/technic-kit-1.0.zip",
            "sha256": "b" * 64,
            "compatible_versions": [
                {"mc_version": "1.20.1", "loader": "forge", "mod_version": "1.0"}
            ],
            "mods": [{"id": "sodium", "status": "required"}],
        }
        with self.assertRaises(SystemExit):
            self.compile_manifest("packs/technic-kit.json", manifest)


if __name__ == "__main__":
    unittest.main()
