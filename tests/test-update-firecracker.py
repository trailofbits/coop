#!/usr/bin/env python3
"""Offline regression tests for the weekly Firecracker proposal."""

from copy import deepcopy
from datetime import datetime, timedelta, timezone
from email.utils import format_datetime
import hashlib
import importlib.util
import io
import json
from pathlib import Path
import tarfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("update", ROOT / "scripts/update-firecracker.py")
update = importlib.util.module_from_spec(spec)
spec.loader.exec_module(update)

NOW = datetime(2026, 12, 16, tzinfo=timezone.utc)
CUTOFF = NOW - timedelta(days=7)
FRESH = CUTOFF + timedelta(seconds=1)


def archive(tag, arch, bad=None):
    output = io.BytesIO()
    with tarfile.open(fileobj=output, mode="w:gz") as tar:
        for name in ("firecracker", "jailer"):
            member = tarfile.TarInfo(f"release-{tag}-{arch}/{name}-{tag}-{arch}")
            data = f"{name}-{tag}-{arch}".encode()
            if name == "jailer" and bad == "link":
                member.type = tarfile.SYMTYPE
                # Give the link a nonzero size and a valid target so only
                # the regular-file requirement prevents hashing the VMM twice.
                member.linkname = f"firecracker-{tag}-{arch}"
            member.size = len(data)
            tar.addfile(member, io.BytesIO(data))
            if name == "jailer" and bad == "duplicate":
                tar.addfile(member, io.BytesIO(data))
    return output.getvalue()


def release(tag):
    assets = []
    for index, arch in enumerate(update.ARCHES):
        data = archive(tag, arch)
        assets.append(
            dict(
                name=f"firecracker-{tag}-{arch}.tgz",
                id=index + 1,
                state="uploaded",
                size=len(data),
                created_at=CUTOFF.isoformat(),
                updated_at=CUTOFF.isoformat(),
                digest="sha256:" + hashlib.sha256(data).hexdigest(),
            )
        )
    return dict(
        tag_name=tag, published_at=CUTOFF.isoformat(), draft=False, prerelease=False, assets=assets
    )


def listing(ci, names):
    return {
        f"firecracker-ci/{ci}/{arch}/{name}": CUTOFF for arch in update.ARCHES for name in names
    }


class UpdateTests(unittest.TestCase):
    def setUp(self):
        self.files = {
            path: (ROOT / path).read_text() for path in [*update.RELEASE_COUNTS, update.SETUP]
        }
        self.current = update.read_pins(self.files)
        self.old = {
            "release": "v1.18.0",
            "ci": "v1.15",
            "kernel": "vmlinux-6.1.155",
            "rootfs": "ubuntu-24.04.squashfs",
        }

    def test_release_and_both_uploads_must_age_seven_days(self):
        self.assertEqual(update.WEEK, timedelta(days=7))
        eligible = release("v1.19.0")
        self.assertEqual(list(update.eligible_releases([eligible], CUTOFF))[0][0], "v1.19.0")
        for field, value in [
            ("draft", True),
            ("prerelease", True),
            ("tag_name", "v1.19.0-rc.1"),
            ("published_at", FRESH.isoformat()),
        ]:
            self.assertEqual(
                list(update.eligible_releases([{**eligible, field: value}], CUTOFF)), []
            )
        for i in range(2):
            for field in ("created_at", "updated_at"):
                candidate = deepcopy(eligible)
                candidate["assets"][i][field] = FRESH.isoformat()
                self.assertEqual(list(update.eligible_releases([candidate], CUTOFF)), [])
        for assets in (eligible["assets"][:1], eligible["assets"] * 2):
            self.assertEqual(
                list(update.eligible_releases([{**eligible, "assets": assets}], CUTOFF)), []
            )
        with self.assertRaises(ValueError):
            update.timestamp("2026-01-01")

    def test_aged_common_guest_set_and_numeric_order(self):
        names = [
            "vmlinux-6.9.9",
            "vmlinux-6.10.1",
            "ubuntu-26.04.squashfs",
            "vmlinux-6.11.0.config",
            "debug/vmlinux-7.0.0",
            "ubuntu-27.04.squashfs?x",
        ]
        objects = listing("v1.18", names)
        guest = update.choose_guest("v1.18", objects, self.old, CUTOFF)
        self.assertEqual(guest, dict(ci="v1.18", kernel=names[1], rootfs=names[2]))
        for arch in update.ARCHES:
            for name in names[1:3]:
                key = f"firecracker-ci/v1.18/{arch}/{name}"
                changed = update.choose_guest("v1.18", {**objects, key: FRESH}, self.old, CUTOFF)
                if name == names[1]:
                    self.assertEqual(changed["kernel"], names[0])
                else:
                    self.assertIsNone(changed)
        for below in (["vmlinux-5.10.9", names[2]], [names[1], "ubuntu-22.04.squashfs"]):
            self.assertIsNone(
                update.choose_guest("v1.18", listing("v1.18", below), self.old, CUTOFF)
            )

    def test_young_candidates_are_skipped_before_download(self):
        young = release("v1.20.0")
        young["assets"][1]["updated_at"] = FRESH.isoformat()
        releases = [[young, release("v1.19.0")], [release("v1.18.0")]]
        names = [self.old["kernel"], self.old["rootfs"]]

        def objects(ci):
            result = listing(ci, names)
            if ci == "v1.19":
                result[next(iter(result))] = FRESH
            return result

        with (
            patch.object(update.subprocess, "check_output", return_value=json.dumps(releases)),
            patch.object(update, "list_dated_ci", return_value=[]),
            patch.object(update, "list_guest", side_effect=objects),
            patch.object(update, "release_hashes", side_effect=lambda *args: {}) as runtime,
            patch.object(update, "guest_hash") as guest,
        ):
            pins = update.discover(self.old, CUTOFF)
        self.assertEqual(pins["release"], "v1.19.0")
        self.assertEqual(pins["ci"], "v1.18")
        self.assertEqual([call.args[0] for call in runtime.call_args_list], ["v1.19.0"] * 2)
        self.assertEqual([call.args[0] for call in guest.call_args_list], ["v1.18"] * 4)

    def test_incomplete_listing_or_no_eligible_set_stops_before_download(self):
        listing_data = b"<ListBucketResult><IsTruncated>true</IsTruncated></ListBucketResult>"
        with patch.object(update, "urlopen", return_value=io.BytesIO(listing_data)):
            with self.assertRaisesRegex(ValueError, "Incomplete"):
                update.list_guest("v1.18")
        with (
            patch.object(update.subprocess, "check_output") as fetch,
            patch.object(update, "list_dated_ci", return_value=[]),
            patch.object(update, "list_guest", return_value={}),
            patch.object(update, "release_hashes") as download,
        ):
            fetch.return_value = json.dumps([[release("v1.17.0")]])
            with self.assertRaisesRegex(ValueError, "No eligible Firecracker"):
                update.discover(self.old, CUTOFF)
            fetch.return_value = json.dumps([[release("v1.18.0")]])
            with self.assertRaisesRegex(ValueError, "No eligible guest"):
                update.discover(self.old, CUTOFF)
            download.assert_not_called()

    def test_list_dated_ci_paginates_filters_and_orders_newest_first(self):
        urls = []
        pages = [
            (
                b"<ListBucketResult>"
                b"<IsTruncated>true</IsTruncated>"
                b"<NextContinuationToken>a+b/c==</NextContinuationToken>"
                b"<CommonPrefixes><Prefix>firecracker-ci/4360-tmp-artifacts/</Prefix></CommonPrefixes>"
                b"<CommonPrefixes><Prefix>firecracker-ci/v1.15/</Prefix></CommonPrefixes>"
                b"<CommonPrefixes><Prefix>firecracker-ci/20261209-90f750c9a2cf-0/</Prefix></CommonPrefixes>"
                b"<CommonPrefixes><Prefix>firecracker-ci/20261216-389b9d58e0cc-2/</Prefix></CommonPrefixes>"
                b"<CommonPrefixes><Prefix>firecracker-ci/20261216-../escape/</Prefix></CommonPrefixes>"
                b"</ListBucketResult>"
            ),
            (
                b"<ListBucketResult>"
                b"<IsTruncated>false</IsTruncated>"
                b"<CommonPrefixes><Prefix>firecracker-ci/20261216-389b9d58e0cc-10/</Prefix></CommonPrefixes>"
                b"<CommonPrefixes><Prefix>firecracker-ci/20261216-nothex!-0/</Prefix></CommonPrefixes>"
                b"</ListBucketResult>"
            ),
        ]

        def fetch(url, timeout):
            urls.append(url)
            return io.BytesIO(pages[len(urls) - 1])

        with patch.object(update, "urlopen", side_effect=fetch):
            result = update.list_dated_ci()

        self.assertEqual(
            result,
            [
                "20261216-389b9d58e0cc-10",
                "20261216-389b9d58e0cc-2",
                "20261209-90f750c9a2cf-0",
            ],
        )
        self.assertEqual(len(urls), 2)
        self.assertIn("continuation-token=a%2Bb%2Fc%3D%3D", urls[1])

        bad_pages = [
            (b"<ListBucketResult><IsTruncated>true</IsTruncated></ListBucketResult>", "Incomplete"),
            (b"<ListBucketResult><IsTruncated>maybe</IsTruncated></ListBucketResult>", "Invalid"),
        ]
        for body, message in bad_pages:
            with patch.object(update, "urlopen", return_value=io.BytesIO(body)):
                with self.assertRaisesRegex(ValueError, message):
                    update.list_dated_ci()

        loop_page = (
            b"<ListBucketResult>"
            b"<IsTruncated>true</IsTruncated>"
            b"<NextContinuationToken>next</NextContinuationToken>"
            b"</ListBucketResult>"
        )
        with patch.object(update, "urlopen", side_effect=lambda *a, **kw: io.BytesIO(loop_page)):
            with self.assertRaisesRegex(ValueError, "page limit"):
                update.list_dated_ci()

    def test_discover_prefers_aged_dated_ci_and_never_downgrades_dated_pin(self):
        releases = [[release("v1.19.0")]]
        dated_dirs = [
            "20261216-389b9d58e0cc-0",
            "20261209-90f750c9a2cf-0",
            "20261202-5d68cf7f7993-0",
        ]
        names = ["vmlinux-6.18.65", "ubuntu-24.04.squashfs"]

        def objects(ci):
            result = listing(ci, names)
            if ci == "20261216-389b9d58e0cc-0":
                result[next(iter(result))] = FRESH
            return result

        with (
            patch.object(update.subprocess, "check_output", return_value=json.dumps(releases)),
            patch.object(update, "list_dated_ci", return_value=dated_dirs),
            patch.object(update, "list_guest", side_effect=objects) as guest_list,
            patch.object(update, "release_hashes", side_effect=lambda *args: {}),
            patch.object(update, "guest_hash", side_effect=lambda *args: {}),
        ):
            pins = update.discover(self.old, CUTOFF)
        self.assertEqual(pins["release"], "v1.19.0")
        self.assertEqual(pins["ci"], "20261209-90f750c9a2cf-0")
        self.assertEqual(pins["kernel"], "vmlinux-6.18.65")
        self.assertEqual(
            [call.args[0] for call in guest_list.call_args_list],
            ["20261216-389b9d58e0cc-0", "20261209-90f750c9a2cf-0"],
        )

        # Once pinned to a dated CI directory, older dated builds and legacy vX.Y are never queried.
        dated_current = {**self.old, "ci": "20261216-389b9d58e0cc-0"}
        with (
            patch.object(update.subprocess, "check_output", return_value=json.dumps(releases)),
            patch.object(update, "list_dated_ci", return_value=dated_dirs),
            patch.object(update, "list_guest", side_effect=objects) as guest_list,
            patch.object(update, "release_hashes") as download,
        ):
            with self.assertRaisesRegex(ValueError, "No eligible guest"):
                update.discover(dated_current, CUTOFF)
        self.assertEqual(
            [call.args[0] for call in guest_list.call_args_list],
            ["20261216-389b9d58e0cc-0"],
        )
        download.assert_not_called()

    def test_only_a_change_emits_a_proposal(self):
        with (
            patch.object(update.sys, "argv", ["update-firecracker.py"]),
            patch.object(update.sys, "stdout", new_callable=io.StringIO) as output,
            patch.object(update.sys, "stderr", new_callable=io.StringIO),
            patch.object(update, "discover", return_value=self.current) as scan,
            patch.object(update.Path, "write_text") as write,
        ):
            update.main()
            self.assertEqual(output.getvalue(), "")
            scan.return_value = {**self.current, "release": "v90.0.0"}
            update.main()
            fields = dict(line.split("=", 1) for line in output.getvalue().splitlines())
            self.assertEqual(json.loads(fields["proposal"]), scan.return_value)
            self.assertEqual(update.timestamp(fields["cutoff"]), scan.call_args.args[1])
            write.assert_not_called()

    def test_release_archive_digest_and_members(self):
        tag, arch = "v1.19.0", "x86_64"
        data = archive(tag, arch)
        asset = dict(id=1, size=len(data), digest="sha256:" + hashlib.sha256(data).hexdigest())
        with patch.object(update.subprocess, "check_output", return_value=data):
            hashes = update.release_hashes(tag, arch, asset)
            for name, key in (("firecracker", "vmm"), ("jailer", "jailer")):
                expected = hashlib.sha256(f"{name}-{tag}-{arch}".encode()).hexdigest()
                self.assertEqual(hashes[key], expected)
            with self.assertRaises(ValueError):
                update.release_hashes(tag, arch, {**asset, "digest": "sha256:" + "0" * 64})
        for bad in ("link", "duplicate"):
            with self.assertRaises(ValueError):
                update.component_hashes(archive(tag, arch, bad), tag, arch)

    def test_guest_download_must_still_match_aged_listing(self):
        def read(modified, length="4"):
            def get(request, timeout):
                self.assertEqual(
                    request.get_header("If-unmodified-since"), format_datetime(CUTOFF, usegmt=True)
                )
                response = io.BytesIO(b"data")
                response.url = request.full_url
                response.status = 200
                response.headers = {
                    "Last-Modified": format_datetime(modified, usegmt=True),
                    "Content-Length": length,
                }
                return response

            with patch.object(update, "urlopen", side_effect=get):
                return update.guest_hash("v1.15", "x86_64", self.old["kernel"], CUTOFF, CUTOFF)

        self.assertEqual(read(CUTOFF), dict(bytes=4, digest=hashlib.sha256(b"data").hexdigest()))
        for date, size in ((FRESH, "4"), (CUTOFF - timedelta(days=1), "4"), (CUTOFF, "5")):
            with self.assertRaises(ValueError):
                read(date, size)

    def test_render_updates_all_mirrors_and_is_idempotent(self):
        current = self.current
        self.assertEqual(update.render(self.files, current, current), self.files)
        new = deepcopy(current)
        new.update(
            release="v90.0.0", ci="v90.0", kernel="vmlinux-90.0.0", rootfs="ubuntu-90.04.squashfs"
        )
        for arch in update.ARCHES:
            for key in ("archive", "vmm", "jailer", *update.GUEST):
                digest = hashlib.sha256((arch + key).encode()).hexdigest()
                new[arch][key] = (
                    dict(bytes=12345678, digest=digest) if key in update.GUEST else digest
                )
        files = update.render(self.files, current, new)
        self.assertEqual(update.read_pins(files), new)
        self.assertEqual(update.render(files, new, new), files)
        for path in update.RELEASE_COUNTS:
            self.assertIn(new["release"], files[path])
            self.assertNotIn(current["release"], files[path])
        for arch in update.ARCHES:
            for key in ("vmm", "jailer"):
                self.assertIn(new[arch][key], files[update.INTEGRATION])
        for key in ("ci", *update.GUEST):
            self.assertIn(new[key], files[update.BACKENDS])
        with self.assertRaises(ValueError):
            update.render({**self.files, update.INTEGRATION: ""}, current, new)

    def test_reject_replacements_downgrades_and_untrusted_output(self):
        for key, value in [
            ("release", "v0.0.1"),
            ("ci", "v0.1"),
            ("kernel", "vmlinux-9.0.0\nbad"),
            ("rootfs", "../image"),
        ]:
            with self.assertRaises(ValueError):
                update.render(self.files, self.current, {**self.current, key: value})
        for key in ("archive", "vmm", "jailer", *update.GUEST):
            changed = deepcopy(self.current)
            if key in update.GUEST:
                changed["aarch64"][key]["digest"] = "0" * 64
            else:
                changed["x86_64"][key] = "0" * 64
            with self.assertRaises(ValueError):
                update.render(self.files, self.current, changed)

    def test_render_transitions_legacy_to_dated_ci_and_rejects_downgrades(self):
        dated = deepcopy(self.current)
        dated.update(ci="20261216-389b9d58e0cc-2", kernel="vmlinux-6.18.65")
        for arch in update.ARCHES:
            for kind in update.GUEST:
                dated[arch][kind] = dict(
                    bytes=12345678,
                    digest=hashlib.sha256((arch + kind + "dated").encode()).hexdigest(),
                )
        rendered = update.render(self.files, self.current, dated)
        self.assertEqual(update.read_pins(rendered), dated)
        self.assertEqual(update.render(rendered, dated, dated), rendered)

        newer_seq = deepcopy(dated)
        newer_seq["ci"] = "20261216-389b9d58e0cc-10"
        rendered_seq = update.render(rendered, dated, newer_seq)
        self.assertEqual(update.read_pins(rendered_seq), newer_seq)

        for older_ci in ("v1.15", "20261209-90f750c9a2cf-0", "20261216-389b9d58e0cc-2"):
            downgrade = deepcopy(newer_seq)
            downgrade["ci"] = older_ci
            with self.assertRaisesRegex(ValueError, "Invalid or older ci"):
                update.render(rendered_seq, newer_seq, downgrade)


if __name__ == "__main__":
    unittest.main()
