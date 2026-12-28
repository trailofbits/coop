#!/usr/bin/env python3
"""Check or propose Firecracker pins. Only the read-only job contacts upstream."""

from datetime import datetime, timedelta, timezone
from email.utils import format_datetime, parsedate_to_datetime
import gzip
import hashlib
import io
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tarfile
from urllib.parse import urlencode
from urllib.request import Request, urlopen
import xml.etree.ElementTree as ET

ROOT = Path(__file__).resolve().parents[1]
ARCHES = ("x86_64", "aarch64")
RELEASES = "repos/firecracker-microvm/firecracker/releases"
BUCKET = "https://s3.amazonaws.com/spec.ccfc.min/"
WEEK = timedelta(days=7)
MIB = 1024 * 1024
MAX_LIST_PAGES = 20
MAX_DATED_CI_CANDIDATES = 16
NUMBER = r"(?:0|[1-9][0-9]{0,5})"
TRIPLE = rf"{NUMBER}\.{NUMBER}\.{NUMBER}"
DATED_CI = r"[0-9]{8}-[0-9a-f]{7,40}-[0-9]{1,5}"
LEGACY_CI = rf"v{NUMBER}\.{NUMBER}"
PATTERNS = {
    "release": rf"v{TRIPLE}",
    "ci": rf"(?:{DATED_CI}|{LEGACY_CI})",
    "kernel": rf"vmlinux-{TRIPLE}",
    "rootfs": r"ubuntu-[0-9]{2}\.(?:04|10)\.squashfs",
}
GUEST = ("kernel", "rootfs")
DIGEST = r"[0-9a-f]{64}"


def version(name):
    return tuple(map(int, re.findall("[0-9]+", name)))


def ci_key(name):
    """Order legacy vX.Y directories below dated YYYYMMDD-<sha>-<seq> snapshots."""
    if re.fullmatch(LEGACY_CI, name):
        return (0, *version(name))
    if re.fullmatch(DATED_CI, name):
        date, commit, seq = name.split("-")
        return (1, int(date), commit, int(seq))
    raise ValueError(f"Invalid CI directory: {name}")


def timestamp(value):
    date = datetime.fromisoformat(value.replace("Z", "+00:00"))
    if date.tzinfo is None:
        raise ValueError("Missing timezone")
    return date.astimezone(timezone.utc)


def eligible_releases(releases, cutoff):
    """Both the publication and the last upload of each archive must qualify."""
    for release in releases:
        tag = release["tag_name"]
        if release["draft"] or release["prerelease"] or not re.fullmatch(PATTERNS["release"], tag):
            continue
        published = timestamp(release["published_at"])
        if published > cutoff:
            continue
        archives = {}
        for arch in ARCHES:
            name = f"firecracker-{tag}-{arch}.tgz"
            matches = [a for a in release["assets"] if a["name"] == name]
            if len(matches) != 1 or matches[0]["state"] != "uploaded":
                break
            asset = matches[0]
            if max(timestamp(asset[k]) for k in ("created_at", "updated_at")) > cutoff:
                break
            archives[arch] = asset
        else:
            yield tag, archives


def release_hashes(tag, arch, asset):
    # Fetch by asset ID and compare with the digest in the aged metadata.
    if type(asset["id"]) is not int or not 0 < asset["size"] <= 128 * MIB:
        raise ValueError("Invalid archive metadata")
    archive = subprocess.check_output(
        [
            "gh",
            "api",
            "-H",
            "Accept: application/octet-stream",
            f"{RELEASES}/assets/{asset['id']}",
        ],
        timeout=180,
    )
    digest = hashlib.sha256(archive).hexdigest()
    if len(archive) != asset["size"] or asset["digest"] != f"sha256:{digest}":
        raise ValueError(f"Release archive mismatch for {arch}")
    return {"archive": digest, **component_hashes(archive, tag, arch)}


def component_hashes(archive, tag, arch):
    # Bound decompression and read only the two regular files setup installs.
    with gzip.GzipFile(fileobj=io.BytesIO(archive)) as stream:
        data = stream.read(256 * MIB + 1)
    if len(data) > 256 * MIB:
        raise ValueError("Oversized release contents")
    hashes = {}
    with tarfile.open(fileobj=io.BytesIO(data), mode="r:") as tar:
        for key, binary in (("vmm", "firecracker"), ("jailer", "jailer")):
            name = f"release-{tag}-{arch}/{binary}-{tag}-{arch}"
            members = [m for m in tar if m.name == name]
            if len(members) != 1 or not members[0].isfile() or not 0 < members[0].size <= len(data):
                raise ValueError(f"Expected one regular {binary} for {arch}")
            with tar.extractfile(members[0]) as file:
                hashes[key] = hashlib.sha256(file.read()).hexdigest()
    return hashes


def list_dated_ci():
    """Return dated firecracker-ci/YYYYMMDD-<sha>-<seq> directories, newest first."""
    directories = set()
    token = None
    for _ in range(MAX_LIST_PAGES):
        params = {"list-type": "2", "prefix": "firecracker-ci/", "delimiter": "/"}
        if token is not None:
            params["continuation-token"] = token
        with urlopen(f"{BUCKET}?{urlencode(params)}", timeout=30) as response:
            listing = ET.fromstring(response.read(4 * MIB))
        for item in listing.findall("{*}CommonPrefixes"):
            prefix = item.findtext("{*}Prefix") or ""
            if not prefix.startswith("firecracker-ci/") or not prefix.endswith("/"):
                continue
            name = prefix[len("firecracker-ci/") : -1]
            if re.fullmatch(DATED_CI, name):
                directories.add(name)
        truncated = listing.findtext("{*}IsTruncated")
        if truncated == "false":
            return sorted(directories, key=ci_key, reverse=True)
        if truncated != "true":
            raise ValueError("Invalid S3 truncation flag")
        token = listing.findtext("{*}NextContinuationToken")
        if not token:
            raise ValueError("Incomplete S3 prefix listing")
    raise ValueError("S3 prefix listing exceeded page limit")


def list_guest(ci):
    prefix = f"firecracker-ci/{ci}/"
    with urlopen(f"{BUCKET}?list-type=2&prefix={prefix}", timeout=30) as response:
        listing = ET.fromstring(response.read(4 * MIB))
    if listing.findtext("{*}IsTruncated") != "false":
        raise ValueError("Incomplete S3 listing")
    objects = {}
    for item in listing.findall("{*}Contents"):
        key = item.findtext("{*}Key")
        if key in objects:
            raise ValueError("Duplicate S3 key")
        objects[key] = timestamp(item.findtext("{*}LastModified"))
    return objects


def choose_guest(ci, objects, current, cutoff):
    """Choose one compatible pair of names available on both architectures."""
    selected = {"ci": ci}
    for kind in GUEST:
        common = None
        for arch in ARCHES:
            prefix = f"firecracker-ci/{ci}/{arch}/"
            names = {
                key[len(prefix) :]
                for key, modified in objects.items()
                if modified <= cutoff
                and key.startswith(prefix)
                and re.fullmatch(PATTERNS[kind], key[len(prefix) :])
            }
            common = names if common is None else common & names
        if not common:
            return None
        selected[kind] = max(common, key=version)
        if version(selected[kind]) < version(current[kind]):
            return None
    return selected


def guest_hash(ci, arch, name, modified, cutoff):
    # If the object was replaced since listing, never accept the new bytes.
    url = f"{BUCKET}firecracker-ci/{ci}/{arch}/{name}"
    request = Request(url, headers={"If-Unmodified-Since": format_datetime(cutoff, usegmt=True)})
    digest = hashlib.sha256()
    size = 0
    with urlopen(request, timeout=60) as response:
        actual = parsedate_to_datetime(response.headers["Last-Modified"])
        if (
            response.status != 200
            or response.url != url
            or actual > cutoff
            or actual != modified.replace(microsecond=0)
        ):
            raise ValueError("S3 object changed during discovery")
        while chunk := response.read(MIB):
            size += len(chunk)
            if size > 512 * MIB:
                raise ValueError("Oversized guest artifact")
            digest.update(chunk)
        if not size or size != int(response.headers["Content-Length"]):
            raise ValueError("Guest artifact length mismatch")
    return {"bytes": size, "digest": digest.hexdigest()}


def discover(current, cutoff):
    pages = json.loads(
        subprocess.check_output(
            [
                "gh",
                "api",
                "--paginate",
                "--slurp",
                f"{RELEASES}?per_page=100",
            ],
            timeout=120,
        )
    )
    eligible = sorted(
        eligible_releases((release for page in pages for release in page), cutoff),
        key=lambda pair: version(pair[0]),
        reverse=True,
    )
    if not eligible or version(eligible[0][0]) < version(current["release"]):
        raise ValueError("No eligible Firecracker release at or above the current pin")
    tag, archives = eligible[0]
    # Prefer dated CI build snapshots (newest first), then fall back to legacy
    # release-versioned firecracker-ci/vX.Y/ directories while current["ci"] is legacy.
    dated = [ci for ci in list_dated_ci() if ci_key(ci) >= ci_key(current["ci"])][
        :MAX_DATED_CI_CANDIDATES
    ]
    legacy = (
        list(
            dict.fromkeys(
                release.rsplit(".", 1)[0]
                for release, _ in eligible
                if version(release)[:2] >= version(current["ci"])
            )
        )
        if re.fullmatch(LEGACY_CI, current["ci"])
        else []
    )
    for ci in [*dated, *legacy]:
        objects = list_guest(ci)
        guest = choose_guest(ci, objects, current, cutoff)
        if guest:
            break
    else:
        raise ValueError("No eligible guest artifact set at or above current pins")

    pins = {"release": tag, **guest}
    for arch in ARCHES:
        pins[arch] = release_hashes(tag, arch, archives[arch])
        for kind in GUEST:
            name = pins[kind]
            modified = objects[f"firecracker-ci/{ci}/{arch}/{name}"]
            pins[arch][kind] = guest_hash(ci, arch, name, modified, cutoff)
    return pins


VMM = "src/firecracker_install.rs"
SETUP = "src/setup.rs"
BACKENDS = "docs/backends.md"
INTEGRATION = "tests/integration.sh"
RELEASE_COUNTS = {
    VMM: 3,
    BACKENDS: 3,
    INTEGRATION: 2,
    "config.example.toml": 1,
    "docs/configuration.md": 2,
    "docs/commands.md": 1,
}


def one(pattern, text):
    matches = re.findall(pattern, text, re.M)
    if len(matches) != 1:
        raise ValueError(f"Expected one match for {pattern}")
    return matches[0]


def read_pins(files):
    pins = {
        "release": one(r'^pub\(crate\) const RELEASE: &str = "([^"]+)";$', files[VMM]),
        "ci": one(r'"\{S3_BUCKET\}/firecracker-ci/([^/]+)/', files[SETUP]),
    }
    for arch in ARCHES:
        pins[arch] = {
            key: one(rf'^const {arch.upper()}_{key.upper()}: &str = "({DIGEST})";$', files[VMM])
            for key in ("archive", "vmm", "jailer")
        }
    for kind in GUEST:
        block = one(rf"(?s:    fn {kind}\(arch: Architecture\).*?(\n.*?\n    \}}))", files[SETUP])
        pins[kind] = one(r'name: "([^"]+)"', block)
        for arch in ARCHES:
            size, digest = one(
                rf'Architecture::{arch.capitalize()} => \(\s+([0-9_]+),\s+"({DIGEST})",',
                block,
            )
            pins[arch][kind] = {"bytes": int(size), "digest": digest}
    return pins


def guest_pair(item):
    return f'{item["bytes"]:_},\n                "{item["digest"]}"'


def render(files, current, pins):
    """Only substitute validated scalars, and fail on stale mirrors or republished keys."""
    updated = files.copy()

    def replace(path, old, new, count=1):
        if updated[path].count(old) != count:
            raise ValueError(f"Unexpected pin count in {path} for {old}")
        updated[path] = updated[path].replace(old, new)

    for key, pattern in PATTERNS.items():
        if not re.fullmatch(pattern, pins[key]):
            raise ValueError(f"Invalid or older {key}")
        order = ci_key if key == "ci" else version
        if order(pins[key]) < order(current[key]):
            raise ValueError(f"Invalid or older {key}")
    if re.fullmatch(LEGACY_CI, pins["ci"]) and version(pins["ci"]) > version(pins["release"])[:2]:
        raise ValueError("Guest CI directory is newer than the VMM")

    for path, count in RELEASE_COUNTS.items():
        replace(path, current["release"], pins["release"], count)
    for path, count in ((SETUP, 2), (BACKENDS, 1)):
        replace(path, f"firecracker-ci/{current['ci']}/", f"firecracker-ci/{pins['ci']}/", count)
        for kind in GUEST:
            replace(path, current[kind], pins[kind], count)

    for arch in ARCHES:
        old, new = current[arch], pins[arch]
        for key in ("archive", "vmm", "jailer"):
            if not re.fullmatch(DIGEST, new[key]):
                raise ValueError("Invalid release digest")
            if pins["release"] == current["release"] and old[key] != new[key]:
                raise ValueError("Current release bytes changed, investigate before repinning")
            replace(VMM, old[key], new[key])
            if key != "archive":
                replace(INTEGRATION, old[key], new[key])
        for kind in GUEST:
            size = new[kind]["bytes"]
            if (
                type(size) is not int
                or not 0 < size <= 512 * MIB
                or not re.fullmatch(DIGEST, new[kind]["digest"])
            ):
                raise ValueError("Invalid guest artifact pin")
            if (
                pins["ci"] == current["ci"]
                and pins[kind] == current[kind]
                and old[kind] != new[kind]
            ):
                raise ValueError("Current guest bytes changed, investigate before repinning")
            replace(SETUP, guest_pair(old[kind]), guest_pair(new[kind]))
    if read_pins(updated) != pins:
        raise ValueError("Rendered pins disagree with proposal")
    return updated


def main():
    files = {path: (ROOT / path).read_text() for path in [*RELEASE_COUNTS, SETUP]}
    current = read_pins(files)
    if sys.argv[1:] == ["--apply"]:
        pins = json.loads(os.environ["PROPOSAL"])
        for path, source in render(files, current, pins).items():
            if source != files[path]:
                (ROOT / path).write_text(source)
        for key in PATTERNS:
            print(f"{key}={pins[key]}")
    elif not sys.argv[1:]:
        cutoff = datetime.now(timezone.utc) - WEEK
        pins = discover(current, cutoff)
        print(f"Checked both architectures through {cutoff.isoformat()}", file=sys.stderr)
        if render(files, current, pins) != files:
            print("proposal=" + json.dumps(pins, separators=(",", ":")))
            print("cutoff=" + cutoff.isoformat())
        else:
            print("All pins match the eligible artifacts.", file=sys.stderr)
    else:
        sys.exit("Usage: update-firecracker.py [--apply]")


if __name__ == "__main__":
    main()
