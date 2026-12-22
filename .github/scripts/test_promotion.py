import json
import os
import subprocess
import unittest
from contextlib import chdir, redirect_stdout
from hashlib import sha256
from io import StringIO
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

import release

TAG = "0.1.0"
REPO = "owner/repo"
RELEASES = f"repos/{REPO}/releases"
DRAFT = f"{RELEASES}/7"
UPLOAD = f"https://uploads.github.com/{DRAFT}/assets"
COMMIT = f"repos/{REPO}/commits/refs/tags/{TAG}"


class PromotionTests(unittest.TestCase):
    def setUp(self):
        self.staged = Path(self.enterContext(TemporaryDirectory()))
        self.expected = {}
        for target in release.TARGETS:
            folder = self.staged / f"graphlite-{target}"
            folder.mkdir()
            archive = folder / f"graphlite-{target}.tar.gz"
            archive.write_text(target)
            digest = sha256(target.encode()).hexdigest()
            Path(f"{archive}.sha256").write_text(digest + "\n")
            self.expected[archive.name] = f"sha256:{digest}"

        self.draft: bool | None = None
        self.assets = {}
        self.writes = []
        self.interrupt = ""
        self.bad_digest = ""
        self.tag_sha = "abc"
        self.enterContext(patch.dict(os.environ, GITHUB_REPOSITORY=REPO))
        self.enterContext(
            patch.object(release.subprocess, "check_output", return_value="abc\n")
        )
        self.gh = self.enterContext(
            patch.object(release, "gh", side_effect=self.mock_gh)
        )

    def mock_gh(self, *args):
        current = {
            "id": 7,
            "tag_name": TAG,
            "draft": self.draft,
            "assets": list(self.assets.values()),
        }
        if args == ("api", RELEASES, "--paginate", "--slurp"):
            return json.dumps([[], [current] if self.draft is not None else []])
        if args == ("api", COMMIT):
            return json.dumps({"sha": self.tag_sha})
        if args == ("api", DRAFT):
            return json.dumps(current)
        if args == (
            "release",
            "create",
            TAG,
            "--repo",
            REPO,
            "--verify-tag",
            "--draft",
            "--title",
            TAG,
            "--generate-notes",
        ):
            self.assertIsNone(self.draft)
            self.writes.append("create")
            self.draft = True
            return ""

        self.assertIs(self.draft, True, args)
        if args[:2] == ("api", UPLOAD):
            archive = Path(args[7])
            name = archive.name
            self.assertEqual(
                args[2:],
                (
                    "--method",
                    "POST",
                    "-H",
                    "Content-Type: application/gzip",
                    "--input",
                    str(archive),
                    "-f",
                    f"name={name}",
                ),
            )
            self.assertNotIn(name, self.assets)
            self.writes.append(name)
            digest = "sha256:" + sha256(archive.read_bytes()).hexdigest()
            self.assertEqual(digest, self.expected[name])
            self.assets[name] = {
                "id": list(self.expected).index(name) + 1,
                "name": name,
                "state": "starter" if name == self.interrupt else "uploaded",
                "digest": None
                if name == self.interrupt
                else ("sha256:" + "0" * 64 if name == self.bad_digest else digest),
            }
            if name == self.interrupt:
                raise subprocess.CalledProcessError(1, ["gh", *args])
            return ""
        if args[2:] == ("--method", "DELETE"):
            name = next(
                name
                for name, a in self.assets.items()
                if args[1] == f"{RELEASES}/assets/{a['id']}"
            )
            self.writes.append("delete")
            del self.assets[name]
            return ""
        if args == ("api", DRAFT, "--method", "PATCH", "-F", "draft=false"):
            self.assertEqual(
                {n: a["digest"] for n, a in self.assets.items()}, self.expected
            )
            self.assertEqual(len(self.assets), 3)
            self.writes.append("publish")
            self.draft = False
            return '{"draft":false}'
        self.fail(f"Unexpected gh call: {args}")

    def test_incomplete_or_corrupt_matrix_never_calls_github(self):
        archive = next(self.staged.glob("*/*.tar.gz"))
        archive.unlink()
        with self.assertRaises(FileNotFoundError):
            release.promote_release(TAG, self.staged)
        archive.write_bytes(b"corrupt")
        with self.assertRaisesRegex(ValueError, "Staged SHA-256 mismatch"):
            release.promote_release(TAG, self.staged)
        self.gh.assert_not_called()

    def test_retry_promotes_one_complete_draft_and_leaves_published_release_alone(self):
        first, second, third = self.expected
        self.interrupt = second
        with self.assertRaises(subprocess.CalledProcessError):
            release.promote_release(TAG, self.staged)
        self.assertIs(self.draft, True)

        self.interrupt = ""
        self.bad_digest = third
        with self.assertRaisesRegex(ValueError, "Draft .* SHA-256"):
            release.promote_release(TAG, self.staged)
        self.assertIs(self.draft, True)
        self.assertNotIn("publish", self.writes)

        self.bad_digest = ""
        with redirect_stdout(StringIO()):
            release.promote_release(TAG, self.staged)
            self.assertIs(self.draft, False)
            archive = self.staged / first.removesuffix(".tar.gz") / first
            archive.write_bytes(b"rebuilt archive")
            Path(f"{archive}.sha256").write_text(release.sha256(archive) + "\n")
            release.promote_release(TAG, self.staged)
        self.assertEqual(
            self.writes,
            [
                "create",
                first,
                second,
                "delete",
                second,
                third,
                "delete",
                third,
                "publish",
            ],
        )

    def test_published_retry_requires_uploaded_archives_with_digests(self):
        with redirect_stdout(StringIO()):
            release.promote_release(TAG, self.staged)
        self.writes.clear()
        name = next(iter(self.assets))
        asset = self.assets.pop(name)
        with self.assertRaisesRegex(ValueError, name):
            release.promote_release(TAG, self.staged)
        for fields in (
            {"state": "starter"},
            {"digest": None},
            {"digest": "sha256:invalid"},
        ):
            with self.subTest(fields=fields), self.assertRaisesRegex(ValueError, name):
                self.assets[name] = {**asset, **fields}
                release.promote_release(TAG, self.staged)
        self.assertFalse(self.writes)

    def test_published_retry_rejects_a_moved_tag(self):
        with redirect_stdout(StringIO()):
            release.promote_release(TAG, self.staged)
        self.writes.clear()
        self.tag_sha = "def"
        with self.assertRaisesRegex(ValueError, "no longer points"):
            release.promote_release(TAG, self.staged)
        self.assertFalse(self.writes)


class ArchiveTests(unittest.TestCase):
    def test_version_and_smoke_gate_checksum(self):
        target = "aarch64-apple-darwin"
        with TemporaryDirectory() as directory, chdir(directory):
            binary = Path("target", target, "release", "graphlite")
            binary.parent.mkdir(parents=True)
            checksum = Path("dist", f"graphlite-{target}.tar.gz.sha256")
            binary.write_text("#!/bin/sh\necho 'graphlite 0.1.0-extra'\n")
            binary.chmod(0o755)
            with self.assertRaisesRegex(ValueError, "Expected graphlite"):
                release.stage_archive(TAG, target)
            self.assertFalse(checksum.exists())

            version = '#!/bin/sh\n[ "$1" != --version ] || exec echo "graphlite 0.1.0"\n'
            binary.write_text(version + "exit 1\n")
            with self.assertRaises(subprocess.CalledProcessError):
                release.stage_archive(TAG, target)
            self.assertFalse(checksum.exists())

            binary.write_text(version + 'echo \'{"total_files":0,"total_nodes":0}\'\n')
            with self.assertRaisesRegex(ValueError, "Unexpected index stats"):
                release.stage_archive(TAG, target)
            self.assertFalse(checksum.exists())

            binary.write_text(
                version
                + '[ -f "$2/lib.rs" ] && [ "$5 $6 $7 $8" = "tool --format json index" ] || exit 1\n'
                + 'echo \'{"total_files":1,"total_nodes":2}\'\n'
            )
            release.stage_archive(TAG, target)
            self.assertEqual(
                checksum.read_text().strip(),
                sha256(checksum.with_suffix("").read_bytes()).hexdigest(),
            )
