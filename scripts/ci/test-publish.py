"""Exercise the actual publish step offline, without credentials or a tag."""

import hashlib
import json
import os
from pathlib import Path
import subprocess
import unittest
from unittest.mock import patch

import yaml


workflow = yaml.safe_load(Path(".github/workflows/release.yml").read_text())
publish = workflow["jobs"]["publish"]["steps"][-1]["run"]
tag = "v0.3.2"
releases = "repos/test/relay/releases"


class PublishTests(unittest.TestCase):
    def setUp(self):
        self.release = {
            "id": 42, "tag_name": tag, "name": "ya-relay-server 0.3.2",
            "author": {"login": "github-actions[bot]"}, "draft": True, "assets": [],
        }
        self.matches = [self.release]
        self.uploads = []

    def api(self, args):
        self.assertEqual(args[:2], ["gh", "api"])
        if args[2] == releases + "?per_page=100":
            self.assertIn("--paginate", args)
            return json.dumps([[], self.matches])
        self.assertEqual(args[2], releases + "/42")
        if "PATCH" in args:
            self.assertIn("draft=false", args)
            self.release["draft"] = False
        return json.dumps(self.release)

    def run_command(self, args, check):
        self.assertTrue(check)
        if args[0] == "sha256sum":
            return
        if args[:3] == ["gh", "release", "create"]:
            self.assertFalse(self.matches)
            self.assertIn("--draft", args)
            self.assertIn("--verify-tag", args)
            self.matches.append(self.release)
            return
        self.assertEqual(args[:5], ["gh", "release", "upload", tag, "--clobber"])
        self.assertTrue(self.release["draft"])
        self.uploads.extend(args[5:])
        for name in args[5:]:
            self.release["assets"] = [a for a in self.release["assets"] if a["name"] != name]
            self.release["assets"].append({
                "name": name, "state": "uploaded",
                "digest": "sha256:" + hashlib.sha256(name.encode()).hexdigest(),
            })

    def publish(self):
        with patch.dict(os.environ, GH_REPO="test/relay", RELEASE_TAG=tag), \
                patch.object(Path, "read_bytes", lambda p: str(p).encode()), \
                patch.object(subprocess, "check_output", self.api), \
                patch.object(subprocess, "run", self.run_command):
            exec(publish, {})

    def test_create_and_reject_published_release(self):
        self.matches.clear()
        self.publish()
        self.assertFalse(self.release["draft"])
        self.assertIn("packslip.sigstore.json", self.uploads)
        self.uploads.clear()
        with self.assertRaises(SystemExit):
            self.publish()
        self.assertFalse(self.uploads)

    def test_retry_partial_upload_and_failed_publication(self):
        self.release["assets"] = [
            {"name": "Cargo.lock", "state": "uploaded",
             "digest": "sha256:" + hashlib.sha256(b"Cargo.lock").hexdigest()},
            {"name": "ya-relay-server", "state": "starter"},
            {"name": "packslip.sigstore.json", "state": "uploaded", "digest": "stale"},
        ]
        self.publish()
        self.assertNotIn("Cargo.lock", self.uploads)
        self.assertIn("ya-relay-server", self.uploads)
        self.assertIn("packslip.sigstore.json", self.uploads)
        self.assertFalse(self.release["draft"])
        self.release["draft"] = True
        self.uploads.clear()
        self.publish()
        self.assertFalse(self.uploads)
        self.assertFalse(self.release["draft"])

    def test_refuse_unrelated_assets(self):
        self.release["assets"].append({"name": "other", "state": "starter"})
        with self.assertRaises(SystemExit):
            self.publish()
        self.assertTrue(self.release["draft"])
        self.assertFalse(self.uploads)

    def test_refuse_unrelated_draft(self):
        self.release["author"]["login"] = "someone-else"
        with self.assertRaises(SystemExit):
            self.publish()
        self.assertTrue(self.release["draft"])
        self.assertFalse(self.uploads)

    def test_incomplete_upload_is_not_published(self):
        self.run_command = lambda args, check: None
        with self.assertRaisesRegex(SystemExit, "assets do not match"):
            self.publish()
        self.assertTrue(self.release["draft"])


if __name__ == "__main__":
    unittest.main()
