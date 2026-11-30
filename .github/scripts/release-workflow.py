#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# SPDX-FileCopyrightText: Copyright The Lance Authors

"""Share tested CI inputs between the build, merge, and publication workflows."""

import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tomllib
import zipfile
from concurrent.futures import ThreadPoolExecutor
from itertools import chain
from pathlib import Path
from urllib.parse import urlencode

TARGETS = (
    "aarch64-apple-darwin",
    "aarch64-pc-windows-msvc",
    "aarch64-unknown-linux-gnu",
    "x86_64-pc-windows-msvc",
    "x86_64-unknown-linux-gnu",
)
VERSION = r"(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?"
SHA = r"[0-9a-f]{40}"


def git(*args):
    return subprocess.check_output(["git", *args], text=True).strip()


def api(path, *args, paginate=False, optional=False):
    repo = os.environ["GITHUB_REPOSITORY"]
    options = ["--paginate", "--slurp"] if paginate else []
    command = ["gh", "api", *options, f"repos/{repo}/{path}", *args]
    response = subprocess.run(command, text=True, capture_output=True)
    if response.returncode:
        if optional and re.search(r"\(HTTP 404\)\s*$", response.stderr):
            return None
        raise RuntimeError(f"GitHub API {path}: {response.stderr.strip()}")
    return json.loads(response.stdout) if response.stdout else None


def emit(**outputs):
    with Path(os.environ["GITHUB_OUTPUT"]).open("a") as stream:
        for key, value in outputs.items():
            stream.write(f"{key}={value}\n")


def version_at(commit):
    version = tomllib.loads(git("show", f"{commit}:Cargo.toml"))["package"]["version"]
    if not re.fullmatch(VERSION, version):
        raise ValueError(f"Unsupported lance-c release version {version!r}")
    return version


def release_notes(changelog, version):
    lines = changelog.splitlines()
    headings = []
    fence = ""
    for index, line in enumerate(lines):
        marker = re.match(r"^ {0,3}(`{3,}|~{3,})(.*)$", line)
        if marker:
            if not fence:
                fence = marker[1]
            elif marker[1].startswith(fence) and not marker[2].strip():
                fence = ""
        elif not fence and re.match(r"^#{1,3} ", line):
            headings.append(index)

    headings.append(len(lines))
    entries = [
        "\n".join(lines[start + 1:end]).strip()
        for start, end in zip(headings, headings[1:])
        if lines[start].rstrip() == f"### {version}"
    ]
    if len(entries) == 1 and entries[0]:
        return entries[0]
    raise ValueError(f"CHANGELOG.md must have one nonempty '### {version}' entry")


def matching_runs(tree, head, event, branch=None, head_repository_id=None):
    query = urlencode({"head_sha": head, "event": event, "status": "success", "per_page": 100})
    pages = api(f"actions/workflows/ci.yml/runs?{query}", paginate=True)
    for page in pages:
        for run in page["workflow_runs"]:
            if run["head_sha"] != head or run["event"] != event or run["conclusion"] != "success":
                continue
            if branch is not None and run["head_branch"] != branch:
                continue
            if head_repository_id is not None and run["head_repository"]["id"] != head_repository_id:
                continue
            # On pull_request, the API's head_sha is the PR branch tip. The
            # workflow name includes the synthetic merge commit that CI checks out.
            checked_out = re.fullmatch(rf"CI \(({SHA})\)", run["display_title"])
            if not checked_out:
                continue
            commit = api(f"git/commits/{checked_out[1]}", optional=True)
            if commit and commit["tree"]["sha"] == tree:
                yield run


def pull_runs(tree, pull):
    head = pull["head"]
    if head["repo"] is not None:
        yield from matching_runs(tree, head["sha"], "pull_request", head["ref"], head["repo"]["id"])


def merged_pull_runs(tree, commit):
    for pull in api(f"commits/{commit}/pulls"):
        if pull["merged_at"] and pull["base"]["ref"] == "main" and pull["merge_commit_sha"] == commit:
            yield from pull_runs(tree, pull)


def ci():
    commit = git("rev-parse", "HEAD")
    tree = git("rev-parse", "HEAD^{tree}")
    if os.environ["GITHUB_EVENT_NAME"] == "push":
        try:
            reused = next(merged_pull_runs(tree, commit), None)
        except RuntimeError as error:
            print(f"::warning::{error}. Running CI on main.")
        else:
            if reused:
                print(f"Reusing successful CI run {reused['id']} for source tree {tree}")
                emit(reuse="true")
                return

    version = version_at(commit)
    base = f"{commit}^1"
    is_release = version != version_at(base)
    # Changes to the packaging pipeline exercise the same matrix as a release.
    package_paths = (
        ".github/workflows/ci.yml",
        ".github/workflows/package.yml",
        ".github/workflows/release.yml",
        ".github/scripts/pack-release.cmake",
        ".github/scripts/release-workflow.py",
        ".github/scripts/verify-release-inputs.py",
    )
    package_changed = bool(git("diff", "--name-only", base, commit, "--", *package_paths))
    if is_release or package_changed:
        subprocess.run([sys.executable, ".github/scripts/verify-release-inputs.py"], check=True)
    if is_release:
        release_notes(Path("CHANGELOG.md").read_text(), version)
    emit(version=version, tree=tree, package=str(is_release or package_changed).lower())


def tested_artifacts(run_id, tree):
    through_jobs = api(f"actions/runs/{run_id}/jobs?filter=all&per_page=100", paginate=True)
    pattern = re.compile(rf"Test installed SDK \((sdk-{tree}-(.+)-([0-9]+))\)$")
    tested = {}
    for page in through_jobs:
        for job in page["jobs"]:
            match = pattern.search(job["name"])
            if job["conclusion"] == "success" and match and match[2] in TARGETS:
                candidate = (int(match[3]), match[1])
                tested[match[2]] = max(candidate, tested.get(match[2], candidate))
    if tested.keys() != set(TARGETS):
        return None

    pages = api(f"actions/runs/{run_id}/artifacts?per_page=100", paginate=True)
    artifacts = {
        artifact["name"]: {"id": artifact["id"], "digest": artifact["digest"]}
        for page in pages
        for artifact in page["artifacts"]
        if not artifact["expired"] and re.fullmatch(r"sha256:[0-9a-f]{64}", artifact.get("digest") or "")
    }
    if any(name not in artifacts for _, name in tested.values()):
        return None
    return {target: artifacts[tested[target][1]] for target in TARGETS}


def select():
    number = os.environ["RELEASE_PR"]
    if not re.fullmatch(r"[1-9][0-9]*", number):
        raise ValueError("Enter the number of the release pull request")
    publish = os.environ["RELEASE_PUBLISH"] == "true"
    if publish and os.environ["GITHUB_REF"] != "refs/heads/main":
        raise ValueError("Run the publication workflow from main")
    pull = api(f"pulls/{number}")
    if pull["base"]["ref"] != "main" or (publish and not pull["merged"]):
        raise ValueError("Publishing requires a release pull request merged into main")
    commit = pull["merge_commit_sha"]
    if not commit or not re.fullmatch(SHA, commit):
        raise ValueError(f"PR #{number} has no testable merge commit")
    git("fetch", "--no-tags", "--depth=2", "origin", commit)
    tree = git("rev-parse", f"{commit}^{{tree}}")
    version = version_at(commit)
    if publish and version == version_at(f"{commit}^1"):
        raise ValueError(f"PR #{number} did not introduce release version {version}")
    notes = release_notes(git("show", f"{commit}:CHANGELOG.md"), version)

    runs = pull_runs(tree, pull)
    if pull["merged"]:
        # Main only rebuilds when the PR CI did not cover the merged tree.
        runs = chain(runs, matching_runs(tree, commit, "push", "main"))
    for run in runs:
        artifacts = tested_artifacts(run["id"], tree)
        if artifacts:
            plan = {"version": version, "commit": commit, "notes": notes, "artifacts": artifacts}
            emit(plan=json.dumps(plan, separators=(",", ":")))
            print(f"CI run {run['id']} covered {tree} on all five targets for {commit}")
            return
    raise ValueError(f"No complete tested SDKs for PR #{number} at tree {tree}")


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def stage_sdk(dist, target, artifact, version):
    archive = f"lance-c-v{version}-{target}.tar.zst"
    filenames = [archive, f"{archive}.sha256", f"{archive}.sha512"]
    payload = dist / f"{artifact['id']}.zip"
    repo = os.environ["GITHUB_REPOSITORY"]
    with payload.open("wb") as stream:
        subprocess.run(
            ["gh", "api", f"repos/{repo}/actions/artifacts/{artifact['id']}/zip"],
            stdout=stream, check=True,
        )
    if f"sha256:{digest(payload)}" != artifact["digest"]:
        raise ValueError(f"Artifact {artifact['id']} digest mismatch")
    with zipfile.ZipFile(payload) as bundle:
        if sorted(bundle.namelist()) != sorted(filenames):
            raise ValueError(f"Unexpected file set in artifact {artifact['id']}")
        for name in filenames:
            with bundle.open(name) as source, (dist / name).open("wb") as destination:
                shutil.copyfileobj(source, destination)
    payload.unlink()

    archive_digests = {algorithm: hashlib.new(algorithm) for algorithm in ("sha256", "sha512")}
    with (dist / archive).open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            for hasher in archive_digests.values():
                hasher.update(chunk)
    for algorithm, hasher in archive_digests.items():
        checksum = dist / f"{archive}.{algorithm}"
        expected = f"{hasher.hexdigest()}  {archive}\n".encode()
        if checksum.read_bytes() != expected:
            raise ValueError(f"Invalid {checksum.name} for artifact {artifact['id']}")
    print(f"Verified {archive} from immutable artifact {artifact['id']}")
    return (dist / f"{archive}.sha512").read_bytes(), archive, archive_digests["sha256"].hexdigest()


def stage(plan):
    dist = Path("dist")
    dist.mkdir()
    with ThreadPoolExecutor(max_workers=len(TARGETS)) as executor:
        packages = list(executor.map(
            lambda target: stage_sdk(dist, target, plan["artifacts"][target], plan["version"]), TARGETS
        ))
    (dist / "SHA512SUMS").write_bytes(b"".join(sums for sums, _, _ in packages))
    verified = {archive: sha256 for _, archive, sha256 in packages}
    for path in sorted(dist.iterdir()):
        if path.name not in verified:
            verified[path.name] = digest(path)
    print(f"Verified complete release asset set ({len(verified)} files)")
    return dist, {name: f"sha256:{sha256}" for name, sha256 in verified.items()}


def get_release(tag):
    for page in api("releases?per_page=100", paginate=True):
        for release in page:
            if release["tag_name"] == tag:
                return release
    return None


def tagged_commit(tag):
    ref = api(f"git/ref/tags/{tag}", optional=True)
    if ref is None:
        return None
    obj = ref["object"]
    if obj["type"] == "tag":
        obj = api(f"git/tags/{obj['sha']}")["object"]
    if obj["type"] != "commit":
        raise ValueError(f"Tag {tag} does not point to a commit")
    return obj["sha"]


def matching_assets(release, expected):
    present = set()
    for asset in release["assets"]:
        name = asset["name"]
        if name not in expected or expected[name] != asset["digest"] or asset["state"] != "uploaded":
            raise ValueError(f"Release {release['tag_name']} has an unexpected asset: {name}")
        present.add(name)
    return present


def is_prerelease(version):
    return "-" in version.split("+", 1)[0]


def publish(plan, dist, expected):
    tag = f"v{plan['version']}"
    commit = plan["commit"]
    prerelease = is_prerelease(plan["version"])
    ref_commit = tagged_commit(tag)
    release = get_release(tag)
    if ref_commit is not None and (ref_commit != commit or release is None):
        raise ValueError(f"Tag {tag} already exists outside this release")
    if release is None:
        release = api(
            "releases", "--method", "POST", "-f", f"tag_name={tag}", "-f", f"name={tag}",
            "-f", f"target_commitish={commit}", "-f", f"body={plan['notes']}",
            "-F", "draft=true", "-F", f"prerelease={str(prerelease).lower()}",
        )
    if (release["target_commitish"] != commit or release["body"] != plan["notes"]
            or release["prerelease"] != prerelease):
        raise ValueError(f"Release {tag} already exists with different source or notes")
    if release["draft"]:
        # GitHub can leave an empty starter asset after an interrupted upload.
        starters = [
            asset for asset in release["assets"]
            if asset["name"] in expected and asset["state"] == "starter"
            and asset["size"] == 0 and not asset.get("digest")
        ]
        if starters:
            for asset in starters:
                api(f"releases/assets/{asset['id']}", "--method", "DELETE")
            release = api(f"releases/{release['id']}")
    missing = expected.keys() - matching_assets(release, expected)
    if release["draft"]:
        if missing:
            subprocess.run(
                ["gh", "release", "upload", tag, *[str(dist / name) for name in sorted(missing)]],
                check=True,
            )
        release = api(f"releases/{release['id']}")
        if matching_assets(release, expected) != expected.keys():
            raise ValueError(f"Draft {tag} has incomplete uploads")
        if ref_commit is None:
            obj = api(
                "git/tags", "--method", "POST", "-f", f"tag={tag}", "-f", f"message=Release {tag}",
                "-f", "type=commit", "-f", f"object={commit}",
            )
            api("git/refs", "--method", "POST", "-f", f"ref=refs/tags/{tag}", "-f", f"sha={obj['sha']}")
        if tagged_commit(tag) != commit:
            raise ValueError(f"Tag {tag} does not point to {commit}")
        api(f"releases/{release['id']}", "--method", "PATCH", "-F", "draft=false")
    elif missing or ref_commit != commit:
        raise ValueError(f"Published release {tag} has different assets or tag")
    emit(assets=json.dumps(expected, separators=(",", ":")))


def verify_public(plan, expected):
    tag = f"v{plan['version']}"
    release = api(f"releases/tags/{tag}")
    if release["draft"] or release["prerelease"] != is_prerelease(plan["version"]) or tagged_commit(tag) != plan["commit"]:
        raise ValueError(f"Release {tag} is not public at {plan['commit']}")
    if matching_assets(release, expected) != expected.keys():
        raise ValueError(f"Published release {tag} has incomplete assets")

    urls = {asset["name"]: asset["browser_download_url"] for asset in release["assets"]}

    def check_archive(url):
        subprocess.run(["curl", "-fsSLI", "--retry", "4", url], stdout=subprocess.DEVNULL, check=True)

    with ThreadPoolExecutor(max_workers=len(TARGETS)) as executor:
        list(executor.map(check_archive, (url for name, url in urls.items() if name.endswith(".tar.zst"))))
    sums = subprocess.check_output(["curl", "-fsSL", "--retry", "4", urls["SHA512SUMS"]])
    if f"sha256:{hashlib.sha256(sums).hexdigest()}" != expected["SHA512SUMS"]:
        raise ValueError(f"Public SHA512SUMS for {tag} does not match the tested artifacts")
    print(f"Verified {release['html_url']} at {plan['commit']} with all {len(expected)} assets")


def main():
    command = sys.argv[1]
    if command == "ci":
        ci()
    elif command == "select":
        select()
    else:
        plan = json.loads(os.environ["RELEASE_PLAN"])
        if command == "verify":
            verify_public(plan, json.loads(os.environ["RELEASE_ASSETS"]))
        elif command == "stage":
            stage(plan)
        elif command == "publish":
            publish(plan, *stage(plan))
        else:
            raise ValueError(f"Unknown release operation {command}")


if __name__ == "__main__":
    try:
        main()
    except (ValueError, RuntimeError) as error:
        raise SystemExit(str(error)) from error
