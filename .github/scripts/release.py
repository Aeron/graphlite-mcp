import argparse
import hashlib
import json
import os
import re
import subprocess
import tomllib
from pathlib import Path
from tempfile import TemporaryDirectory
from urllib.error import HTTPError
from urllib.request import Request, urlopen

TARGETS = (
    "aarch64-apple-darwin",
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
)


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def stage_archive(tag, target):
    archive = Path("dist", f"graphlite-{target}.tar.gz")
    archive.parent.mkdir(exist_ok=True)
    subprocess.run(
        ["tar", "-czf", archive, "-C", f"target/{target}/release", "graphlite"],
        env={**os.environ, "COPYFILE_DISABLE": "1"},
        check=True,
    )

    # Checking the extracted executable rather than the build output
    with TemporaryDirectory() as directory:
        subprocess.run(["tar", "-xzf", archive, "-C", directory], check=True)
        binary = Path(directory, "graphlite")
        version = subprocess.check_output([binary, "--version"], timeout=30)
        if version != f"graphlite {tag}\n".encode():
            raise ValueError(f"Expected graphlite {tag}, got {version!r}")
        # Indexing a real source file to exercise the parser and database migrations
        project = Path(directory, "fixture")
        project.mkdir()
        (project / "lib.rs").write_text("pub fn smoke() {}\n")
        env = {
            key: value
            for key, value in os.environ.items()
            if not key.startswith("GRAPHLITE_")
        }
        stats = json.loads(
            subprocess.check_output(
                [
                    binary,
                    "--project-path",
                    project,
                    "--db-dir",
                    project.parent / "db",
                    "tool",
                    "--format",
                    "json",
                    "index",
                ],
                env=env,
                timeout=30,
            )
        )
        if stats.get("total_files") != 1 or stats.get("total_nodes") != 2:
            raise ValueError(f"Unexpected index stats from {archive.name}: {stats!r}")

    Path(f"{archive}.sha256").write_text(sha256(archive) + "\n")


def gh(*args):
    return subprocess.check_output(["gh", *args])


def gh_api(endpoint, *args):
    return json.loads(gh("api", endpoint, *args))


def find_release(endpoint, tag):
    pages = gh_api(endpoint, "--paginate", "--slurp")
    matches = [item for page in pages for item in page if item["tag_name"] == tag]
    if len(matches) > 1:
        raise ValueError(f"More than one release for {tag}")
    return next(iter(matches), None)


def verify_tag(repo, tag):
    head = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
    if gh_api(f"{repo}/commits/refs/tags/{tag}")["sha"] != head:
        raise ValueError(f"Tag {tag} no longer points to the checked-out commit")


def draft_assets(endpoint, tag):
    current = gh_api(endpoint)
    if current["draft"] is not True or current["tag_name"] != tag:
        raise ValueError(f"Release {tag} is no longer the expected draft")
    return {asset["name"]: asset for asset in current["assets"]}


def asset_digest(asset):
    return asset.get("digest") if asset["state"] == "uploaded" else None


def promote_release(tag, directory):
    # Verifying the complete staged set before any release writes
    expected = {}
    for target in TARGETS:
        name = f"graphlite-{target}.tar.gz"
        archive = directory / f"graphlite-{target}" / name
        digest = sha256(archive)
        if Path(f"{archive}.sha256").read_text() != digest + "\n":
            raise ValueError(f"Staged SHA-256 mismatch for {name}")
        expected[archive] = f"sha256:{digest}"

    repo = os.environ["GITHUB_REPOSITORY"]
    repo_path = f"repos/{repo}"
    releases = f"{repo_path}/releases"
    current = find_release(releases, tag)
    verify_tag(repo_path, tag)
    if current and current["draft"] is False:
        # Accepting published digests without assuming byte-identical rebuilds
        assets = {asset["name"]: asset for asset in current["assets"]}
        for archive in expected:
            asset = assets.get(archive.name)
            if not asset or not re.fullmatch(
                r"sha256:[0-9a-f]{64}", asset_digest(asset) or ""
            ):
                raise ValueError(
                    f"Public release {tag} lacks an uploaded asset with a SHA-256 digest: {archive.name}"
                )
        print(f"Release {tag} has all expected assets; leaving it unchanged.")
        return

    if current is None:
        gh(
            "release",
            "create",
            tag,
            "--repo",
            repo,
            "--verify-tag",
            "--draft",
            "--title",
            tag,
            "--generate-notes",
        )
        current = find_release(releases, tag)
        if current is None:
            raise ValueError(f"Draft for {tag} not found after creation")

    # Binding asset writes to this draft's identifier rather than resolving the tag again
    endpoint = f"{releases}/{current['id']}"
    assets = draft_assets(endpoint, tag)
    expected_digests = {archive.name: digest for archive, digest in expected.items()}
    if assets.keys() - expected_digests.keys():
        raise ValueError(f"Draft {tag} contains unexpected assets")
    for archive, digest in expected.items():
        asset = assets.get(archive.name)
        if asset and asset_digest(asset) == digest:
            continue
        draft_assets(endpoint, tag)
        if asset:
            gh("api", f"{releases}/assets/{asset['id']}", "--method", "DELETE")
        gh(
            "api",
            f"https://uploads.github.com/{endpoint}/assets",
            "--method",
            "POST",
            "-H",
            "Content-Type: application/gzip",
            "--input",
            str(archive),
            "-f",
            f"name={archive.name}",
        )

    # Checking GitHub's digests on the draft immediately before promotion
    verify_tag(repo_path, tag)
    assets = draft_assets(endpoint, tag)
    if {
        name: asset_digest(asset) for name, asset in assets.items()
    } != expected_digests:
        raise ValueError(f"Draft {tag} assets do not match the staged SHA-256 digests")
    result = gh_api(endpoint, "--method", "PATCH", "-F", "draft=false")
    if result["draft"] is not False:
        raise ValueError(f"Release {tag} was not published")
    print(f"Published release {tag} with {len(assets)} verified assets.")


def is_published(crate, version):
    request = Request(
        f"https://crates.io/api/v1/crates/{crate}/{version}",
        headers={"User-Agent": "graphlite-mcp release workflow"},
    )
    try:
        with urlopen(request, timeout=30):
            return True
    except HTTPError as error:
        if error.code == 404:
            return False
        raise


def verify_registry_metadata(package, metadata):
    cargo = [
        item
        for item in metadata.get("packages", [])
        if item.get("registryType") == "cargo"
    ]
    if len(cargo) != 1:
        raise ValueError("server.json must declare exactly one Cargo package")
    for field, actual, expected in (
        ("version", metadata.get("version"), package["version"]),
        ("description", metadata.get("description"), package["description"]),
        (
            "repository.url",
            metadata.get("repository", {}).get("url"),
            package["repository"],
        ),
        ("packages[cargo].identifier", cargo[0].get("identifier"), package["name"]),
        ("packages[cargo].version", cargo[0].get("version"), package["version"]),
    ):
        if actual != expected:
            raise ValueError(
                f"server.json {field} must match Cargo.toml: expected {expected!r}, got {actual!r}"
            )


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("tag")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--check-published", action="store_true")
    mode.add_argument("--stage", choices=TARGETS)
    mode.add_argument("--promote", type=Path)
    args = parser.parse_args()

    # Validating the tag against the checked-out package
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", args.tag):
        parser.error(f"tag {args.tag!r} is not a bare numeric version")
    package = tomllib.loads(Path("Cargo.toml").read_text())["package"]
    version = package["version"]
    if args.tag != version:
        parser.error(f"tag {args.tag!r} does not match Cargo.toml version {version!r}")

    try:
        verify_registry_metadata(package, json.loads(Path("server.json").read_text()))
        print(f"version={version}")
        if args.check_published:
            # Checking only the exact version, without treating registry outages as absence
            published = is_published(package["name"], version)
            print(f"published={str(published).lower()}")
        elif args.stage:
            stage_archive(version, args.stage)
        elif args.promote:
            promote_release(version, args.promote)
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, f"{error}\n")


if __name__ == "__main__":
    main()
