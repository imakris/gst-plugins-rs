"""Exercise the multi-target release gate with explicitly synthetic payloads."""

import hashlib
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import release


class ReleaseGateTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.directory = Path(temporary.name)
        self.commit = "a" * 40
        mock = patch.object(release, "source_commit", return_value=self.commit)
        mock.start()
        self.addCleanup(mock.stop)
        source_name = f"gstrsrtp-{release.CONFIG['version']}-source.tar.gz"
        source_path = self.directory / source_name
        source_path.write_bytes(b"Synthetic source archive for release-gate tests only.\n")
        self.shared = release.identity(self.commit, {
            "archive": source_name, "url": release.asset_url(source_name),
            "sha256": release.digest(source_path),
        })
        release.write_json(self.directory / "source.json", self.shared)
        for target in release.CONFIG["targets"]:
            self.make_package(target)

    def make_package(self, target, *, change=None, corrupt_module=False):
        spec = release.CONFIG["targets"][target]
        stage = self.directory / target
        stage.mkdir(exist_ok=True)
        module = stage / spec["module"]
        module.write_bytes(b"Synthetic plugin bytes; not an executable.\n")
        component = {
            **self.shared, "target": target, "minimum_runtime": spec["minimum_runtime"],
            "gstreamer_version": spec["minimum_runtime"]["gstreamer"],
            "module": {"path": "lib/gstreamer-1.0/" + spec["module"],
                       "sha256": release.digest(module), "plugin_version": "0.15.4-aaaaaaaa"},
        }
        if change:
            change(component)
        release.write_json(stage / "component.json", component)
        if corrupt_module:
            module.write_bytes(b"Different synthetic module with a stale manifest hash.\n")
        for name in ("THIRD_PARTY_NOTICES.txt", "LICENSE-MPL-2.0"):
            (stage / name).write_text("Synthetic legal fixture, not distribution material.\n")
        files = {name: stage / name for name in ("component.json", "THIRD_PARTY_NOTICES.txt", "LICENSE-MPL-2.0")}
        files[component["module"]["path"]] = module
        suffix = ".zip" if target.startswith("windows") else ".tar.xz"
        name = f"gstrsrtp-{release.CONFIG['version']}-{target}{suffix}"
        release.archive_files(self.directory / name, files, 1_700_000_000)
        release.write_json(self.directory / f"{target}.json", {
            **component, "archive": name, "url": release.asset_url(name),
            "sha256": release.digest(self.directory / name),
        })

    def test_complete_release_has_both_targets_and_verified_checksums(self):
        release.assemble(self.directory)
        manifest = json.loads((self.directory / "release.json").read_text())
        self.assertEqual(set(manifest["artifacts"]), {"windows-x86_64", "linux-x86_64"})
        self.assertEqual(manifest["source_commit"], self.commit)
        self.assertEqual(manifest["source"], self.shared["source"])
        sums = (self.directory / "SHA256SUMS").read_text().splitlines()
        self.assertEqual(len(sums), 4)
        for line in sums:
            expected, name = line.split("  ", 1)
            self.assertEqual(expected, hashlib.sha256((self.directory / name).read_bytes()).hexdigest())
        self.assertEqual(len((self.directory / "assets.txt").read_text().splitlines()), 5)

    def test_rejects_mixed_source_commits(self):
        self.make_package("linux-x86_64", change=lambda value: value.update(source_commit="b" * 40))
        with self.assertRaisesRegex(ValueError, "Source/version mismatch"):
            release.assemble(self.directory)

    def test_rejects_module_tampering_even_with_a_fresh_archive_hash(self):
        self.make_package("windows-x86_64", corrupt_module=True)
        with self.assertRaisesRegex(ValueError, "Module/manifest mismatch"):
            release.assemble(self.directory)

    def test_rejects_unqualified_runtime_claim(self):
        self.make_package("linux-x86_64", change=lambda value: value.update(minimum_runtime={"gstreamer": "1.20"}))
        with self.assertRaisesRegex(ValueError, "Runtime/target mismatch"):
            release.assemble(self.directory)

    def test_missing_target_prevents_publication(self):
        (self.directory / "windows-x86_64.json").unlink()
        with self.assertRaises(FileNotFoundError):
            release.assemble(self.directory)
        self.assertFalse((self.directory / "release.json").exists())


if __name__ == "__main__":
    unittest.main()
