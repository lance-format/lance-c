#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# SPDX-FileCopyrightText: Copyright The Lance Authors

import hashlib
import runpy
import shutil
import unittest
import zipfile
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

WORKFLOW = runpy.run_path(Path(__file__).with_name("release-workflow.py"))


class ReleaseSelectionTest(unittest.TestCase):
    def test_notes_are_exactly_the_version_entry(self):
        changelog = """# Changelog

## 0.3.x

### 0.3.0-beta.1

Preview notes.

### 0.3.0

Stable notes.

#### Migration

New instructions.

```sh
# Standalone CMake example
cmake --build build
```

### 0.3.0 previews

History.
"""
        release_notes = WORKFLOW["release_notes"]
        self.assertEqual(
            release_notes(changelog, "0.3.0"),
            "Stable notes.\n\n#### Migration\n\nNew instructions.\n\n"
            "```sh\n# Standalone CMake example\ncmake --build build\n```",
        )
        self.assertEqual(release_notes(changelog, "0.3.0-beta.1"), "Preview notes.")
        with self.assertRaisesRegex(ValueError, "one nonempty"):
            release_notes(changelog, "0.3.0-beta.2")

    def test_retry_selects_only_archives_with_passing_consumer_jobs(self):
        targets = WORKFLOW["TARGETS"]
        tested_artifacts = WORKFLOW["tested_artifacts"]
        tree = "1" * 40
        jobs = []
        artifacts = []

        def add(target, artifact_id, attempt, conclusion):
            name = f"sdk-{tree}-{target}-{attempt}"
            jobs.append({"name": f"SDK ({target}) / Test installed SDK ({name})", "conclusion": conclusion})
            artifacts.append({"name": name, "id": artifact_id, "digest": f"sha256:{'2' * 64}", "expired": False})

        for index, target in enumerate(targets, start=1):
            add(target, index, 1, "success")
        add(targets[0], 10, 2, "failure")
        add(targets[1], 20, 2, "success")
        # Retrying a consumer after a transient failure uses the same archive.
        jobs.append({"name": jobs[-2]["name"], "conclusion": "success"})
        add(targets[0], 30, 3, "failure")

        with patch.dict(tested_artifacts.__globals__, api=lambda path, **_: [
            {"jobs": jobs} if "/jobs?" in path else {"artifacts": artifacts}
        ]):
            selected = tested_artifacts(42, tree)
            self.assertEqual([selected[target]["id"] for target in targets], [10, 20, 3, 4, 5])
            artifacts[-3]["expired"] = True
            self.assertIsNone(tested_artifacts(42, tree))

    def test_requires_the_tested_tree_even_for_the_correct_pr_head(self):
        matching_runs = WORKFLOW["matching_runs"]
        head = "1" * 40
        merge = "2" * 40
        tree = "3" * 40
        run = {
            "head_sha": head, "event": "pull_request", "conclusion": "success",
            "display_title": f"CI ({merge})",
        }

        def github(path, **_):
            if path.startswith("actions/"):
                return [{"workflow_runs": [run]}]
            self.assertEqual(path, f"git/commits/{merge}")
            return {"tree": {"sha": tree}}

        with patch.dict(matching_runs.__globals__, api=github):
            self.assertEqual(list(matching_runs(tree, head, "pull_request")), [run])
            self.assertEqual(list(matching_runs("4" * 40, head, "pull_request")), [])

    def test_archive_sidecars_keep_their_lf_bytes(self):
        stage_sdk = WORKFLOW["stage_sdk"]
        target = "x86_64-pc-windows-msvc"
        version = "0.3.0"
        archive = f"lance-c-v{version}-{target}.tar.zst"
        contents = b"SDK fixture"
        sha256 = hashlib.sha256(contents).hexdigest()
        sha512 = hashlib.sha512(contents).hexdigest()

        with TemporaryDirectory() as temporary:
            fixture = Path(temporary) / "artifact.zip"
            dist = Path(temporary) / "dist"
            dist.mkdir()

            def upload(line_ending):
                with zipfile.ZipFile(fixture, "w") as bundle:
                    bundle.writestr(archive, contents)
                    bundle.writestr(f"{archive}.sha256", f"{sha256}  {archive}{line_ending}")
                    bundle.writestr(f"{archive}.sha512", f"{sha512}  {archive}{line_ending}")
                return {"id": 42, "digest": f"sha256:{hashlib.sha256(fixture.read_bytes()).hexdigest()}"}

            def download(_command, *, stdout, check):
                with fixture.open("rb") as source:
                    shutil.copyfileobj(source, stdout)

            with patch.dict("os.environ", GITHUB_REPOSITORY="lance-format/lance-c"), \
                    patch("subprocess.run", side_effect=download):
                result = stage_sdk(dist, target, upload("\n"), version)
                self.assertEqual(result, (f"{sha512}  {archive}\n".encode(), archive, sha256))
                with self.assertRaisesRegex(ValueError, "Invalid .*\\.sha256"):
                    stage_sdk(dist, target, upload("\r\n"), version)

    def test_resume_accepts_matching_assets_and_rejects_changed_bytes(self):
        matching_assets = WORKFLOW["matching_assets"]
        draft = {"tag_name": "v0.3.0", "assets": [
            {"name": "sdk.tar.zst", "digest": "sha256:archive", "state": "uploaded"},
        ]}
        expected = {"sdk.tar.zst": "sha256:archive", "SHA512SUMS": "sha256:manifest"}
        self.assertEqual(expected.keys() - matching_assets(draft, expected), {"SHA512SUMS"})
        draft["assets"][0]["digest"] = "sha256:different"
        with self.assertRaisesRegex(ValueError, "unexpected asset: sdk.tar.zst"):
            matching_assets(draft, expected)


if __name__ == "__main__":
    unittest.main()
