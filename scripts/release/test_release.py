#!/usr/bin/env python3
"""Tests for release.py and the pure part of smoke.py.

    python3 scripts/release/test_release.py

The release workflow runs them before it plans anything.
"""

import base64
import datetime
import json
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import release  # noqa: E402
import smoke  # noqa: E402
from release import ReleaseError  # noqa: E402

SHA = "1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d"
REPO = "roshanasingh4/segcap"
NOW = datetime.datetime(2026, 1, 2, 3, 4, 5, tzinfo=datetime.timezone.utc)


def env(event, ref, run=57, **extra):
    return dict(
        GITHUB_EVENT_NAME=event,
        GITHUB_REF=ref,
        GITHUB_RUN_NUMBER=str(run),
        GITHUB_SHA=SHA,
        **extra,
    )


def manifest(version, channel, **over):
    m = release.build_manifest(
        version, channel, REPO, over.pop("tag", "canary"), "c2lnbmF0dXJl", SHA, now=NOW
    )
    m.update(over)
    return m


class Versions(unittest.TestCase):
    def test_precedence_follows_semver(self):
        ordered = [
            "0.1.0-canary.9",
            "0.1.0-canary.10",
            "0.1.0-canary.100",
            "0.1.0-dev.1",
            "0.1.0",
            "0.1.1-canary.1",
            "0.2.0-canary.3",
            "0.2.0",
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.beta",
            "1.0.0-beta.2",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "1.0.0",
        ]
        for i, a in enumerate(ordered):
            for j, b in enumerate(ordered):
                self.assertEqual(release.compare_versions(a, b), (i > j) - (i < j), (a, b))
        # Build metadata takes no part.
        self.assertEqual(release.compare_versions("1.0.0+5", "1.0.0+7"), 0)

    def test_malformed_versions_are_refused(self):
        for bad in ["", "1.0", "v1.0.0", "1.0.0-", "01.0.0", "1.0.0-canary.01", "1.0.0 ", None]:
            with self.assertRaises(ReleaseError, msg=bad):
                release.parse_version(bad)

    def test_channel_of_a_version(self):
        self.assertEqual(release.channel_of("1.2.3"), "stable")
        self.assertEqual(release.channel_of("1.2.3-canary.4"), "canary")
        self.assertEqual(release.channel_of("1.2.3-dev.4"), "dev")
        for odd in ["1.2.3-beta.1", "1.2.3-canary", "1.2.3-canary.x", "1.2.3-dev.1.2"]:
            with self.assertRaises(ReleaseError, msg=odd):
                release.channel_of(odd)


class Plan(unittest.TestCase):
    def test_a_push_to_main_is_a_canary_numbered_by_the_run(self):
        p = release.plan(env("push", "refs/heads/main"), "0.1.0")
        self.assertEqual(
            p,
            {
                "channel": "canary",
                "version": "0.1.0-canary.57",
                "release_tag": "canary",
                "tag_made_here": "false",
                "short_sha": "1a2b3c4",
                "installer": "segcap_0.1.0-canary.57_x64-setup.exe",
            },
        )
        later = release.plan(env("push", "refs/heads/main", run=58), "0.1.0")
        self.assertEqual(release.compare_versions(later["version"], p["version"]), 1)
        # The base version moving on keeps the order too.
        bumped = release.plan(env("push", "refs/heads/main", run=58), "0.2.0")
        self.assertEqual(release.compare_versions(bumped["version"], p["version"]), 1)

    def test_tags_decide_dev_and_stable(self):
        dev = release.plan(env("push", "refs/tags/v0.2.0-dev.3"), "0.2.0")
        self.assertEqual((dev["channel"], dev["version"], dev["release_tag"]), ("dev", "0.2.0-dev.3", "v0.2.0-dev.3"))
        stable = release.plan(env("push", "refs/tags/v0.2.0"), "0.2.0")
        self.assertEqual((stable["channel"], stable["version"], stable["release_tag"]), ("stable", "0.2.0", "v0.2.0"))
        self.assertEqual(stable["tag_made_here"], "false")

    def test_a_tag_must_match_the_version_in_the_repository(self):
        for tag in ["v0.3.0", "v0.3.0-dev.1"]:
            with self.assertRaisesRegex(ReleaseError, "bump the version"):
                release.plan(env("push", f"refs/tags/{tag}"), "0.2.0")

    def test_other_tags_and_branches_release_nothing(self):
        for ref in [
            "refs/tags/v1.0",
            "refs/tags/v1.0.0-rc.1",
            "refs/tags/v1.0.0-dev.x",
            "refs/tags/canary",
            "refs/tags/v1.0.0-dev.1; echo hi",
            "refs/heads/feature",
        ]:
            with self.assertRaises(ReleaseError, msg=ref):
                release.plan(env("push", ref), "1.0.0")
        with self.assertRaises(ReleaseError):
            release.plan(env("pull_request", "refs/pull/1/merge"), "1.0.0")

    def test_manual_runs(self):
        dev = release.plan(env("workflow_dispatch", "refs/heads/main", INPUT_CHANNEL="dev"), "0.2.0")
        self.assertEqual((dev["version"], dev["release_tag"], dev["tag_made_here"]), ("0.2.0-dev.57", "v0.2.0-dev.57", "true"))
        canary = release.plan(env("workflow_dispatch", "refs/heads/main", INPUT_CHANNEL="canary"), "0.2.0")
        self.assertEqual((canary["version"], canary["release_tag"]), ("0.2.0-canary.57", "canary"))
        # Only from the default branch: another branch's code must not be
        # signed and offered to a channel by a manual run.
        for channel in ["canary", "dev"]:
            with self.assertRaisesRegex(ReleaseError, "main only", msg=channel):
                release.plan(env("workflow_dispatch", "refs/heads/feature", INPUT_CHANNEL=channel), "0.2.0")
        other = release.plan(env("workflow_dispatch", "refs/heads/trunk", INPUT_CHANNEL="dev", DEFAULT_BRANCH="trunk"), "0.2.0")
        self.assertEqual(other["channel"], "dev")
        for channel in ["stable", "", "nightly"]:
            with self.assertRaises(ReleaseError, msg=channel):
                release.plan(env("workflow_dispatch", "refs/heads/main", INPUT_CHANNEL=channel), "0.2.0")

    def test_the_base_version_must_be_plain(self):
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "tauri.conf.json")
            for version, ok in [("0.1.0", True), ("0.1.0-dev.1", False), ("0.1", False), (None, False)]:
                with open(path, "w", encoding="utf-8") as f:
                    json.dump({"version": version}, f)
                if ok:
                    self.assertEqual(release.read_base_version(path), version)
                else:
                    with self.assertRaises(ReleaseError):
                        release.read_base_version(path)

    def test_the_repository_version_is_plain(self):
        root = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..")
        release.read_base_version(os.path.join(root, "app", "src-tauri", "tauri.conf.json"))


class Overlay(unittest.TestCase):
    def test_without_a_key_only_the_version_changes(self):
        self.assertEqual(release.overlay("0.1.0-canary.5"), {"version": "0.1.0-canary.5"})

    def test_a_key_is_baked_in_and_nothing_asks_the_bundler_to_sign(self):
        o = release.overlay("0.1.0", pubkey="cHVi")
        self.assertEqual(o, {"version": "0.1.0", "plugins": {"updater": {"pubkey": "cHVi"}}})
        with self.assertRaises(ReleaseError):
            release.overlay("not a version")


class Collect(unittest.TestCase):
    def test_picks_the_one_installer(self):
        with tempfile.TemporaryDirectory() as d:
            bundle, out = os.path.join(d, "nsis"), os.path.join(d, "dist")
            os.makedirs(bundle)
            name = "segcap_0.1.0-canary.5_x64-setup.exe"
            with open(os.path.join(bundle, name), "wb") as f:
                f.write(b"MZ")
            self.assertEqual(release.collect(bundle, "0.1.0-canary.5", out), name)
            self.assertEqual(os.listdir(out), [name])
            # Another version's installer in the folder is not guessed at.
            with self.assertRaisesRegex(ReleaseError, "expected exactly"):
                release.collect(bundle, "0.1.0-canary.6", out)


def signature(comment):
    """A `.sig` file shaped like the Tauri CLI's (the bytes are not a real signature)."""
    text = "untrusted comment: signature from tauri secret key\nUlVT\n"
    if comment is not None:
        text += f"trusted comment: {comment}\n"
    return base64.b64encode((text + "c2ln\n").encode()).decode() + "\n"


class Signed(unittest.TestCase):
    NAME = "segcap_0.1.0-canary.5_x64-setup.exe"

    def test_a_signature_for_this_file_and_version_passes(self):
        sig = signature(f"timestamp:1800000000\tfile:{self.NAME}\tversion:0.1.0-canary.5")
        fields = release.check_signed(sig, self.NAME, "0.1.0-canary.5")
        self.assertEqual(fields["version"], "0.1.0-canary.5")

    def test_a_missing_or_different_version_or_file_is_refused(self):
        unbound = signature(f"timestamp:1800000000\tfile:{self.NAME}")
        with self.assertRaisesRegex(ReleaseError, "names no version"):
            release.check_signed(unbound, self.NAME, "0.1.0-canary.5")
        sig = signature(f"timestamp:1800000000\tfile:{self.NAME}\tversion:0.1.0-canary.5")
        with self.assertRaisesRegex(ReleaseError, "made for version 0.1.0-canary.5"):
            release.check_signed(sig, self.NAME, "0.1.0-canary.6")
        with self.assertRaisesRegex(ReleaseError, "made for the file"):
            release.check_signed(sig, "other-setup.exe", "0.1.0-canary.5")

    def test_garbage_is_an_error(self):
        for bad in ["", "not base64 !", signature(None), base64.b64encode(b"\xff\xfe").decode()]:
            with self.assertRaises(ReleaseError, msg=bad):
                release.check_signed(bad, self.NAME, "0.1.0")


class Manifest(unittest.TestCase):
    def test_shape(self):
        m = release.build_manifest(
            "0.1.0-canary.57", "canary", REPO, "canary", " c2lnbmF0dXJl\n", SHA, notes="Hello\r\nthere ", now=NOW
        )
        self.assertEqual(
            m,
            {
                "version": "0.1.0-canary.57",
                "notes": "Hello\nthere",
                "pub_date": "2026-01-02T03:04:05Z",
                "platforms": {
                    "windows-x86_64": {
                        "signature": "c2lnbmF0dXJl",
                        "url": "https://github.com/roshanasingh4/segcap/releases/download/canary/segcap_0.1.0-canary.57_x64-setup.exe",
                    }
                },
                "channel": "canary",
                "rollout_percent": 100,
                "halted": False,
                "commit": SHA,
            },
        )

    def test_an_unsigned_update_is_never_described(self):
        for signature in ["", "  \n"]:
            with self.assertRaisesRegex(ReleaseError, "unsigned"):
                release.build_manifest("0.1.0", "stable", REPO, "v0.1.0", signature, SHA)
        m = manifest("0.1.0-canary.1", "canary")
        m["platforms"]["windows-x86_64"]["signature"] = ""
        with self.assertRaisesRegex(ReleaseError, "unsigned"):
            release.validate_manifest(m)

    def test_version_and_channel_must_agree(self):
        with self.assertRaises(ReleaseError):
            release.build_manifest("0.1.0", "canary", REPO, "canary", "c2ln", SHA)
        with self.assertRaises(ReleaseError):
            release.build_manifest("0.1.0-canary.1", "stable", REPO, "v0.1.0", "c2ln", SHA)
        with self.assertRaises(ReleaseError):
            release.build_manifest("0.1.0", "nightly", REPO, "v0.1.0", "c2ln", SHA)

    def test_a_halt_and_the_floor_carry_over_to_the_next_build(self):
        current = manifest("0.1.0-canary.5", "canary", halted=True, min_supported="0.1.0-canary.3", rollout_percent=25)
        m = release.build_manifest("0.1.0-canary.6", "canary", REPO, "canary", "c2ln", SHA, current=current)
        self.assertTrue(m["halted"])
        self.assertEqual(m["min_supported"], "0.1.0-canary.3")
        # The percentage belongs to one version and starts again.
        self.assertEqual(m["rollout_percent"], 100)
        # Something that is not `true` is not a halt.
        current["halted"] = "yes"
        self.assertFalse(release.build_manifest("0.1.0-canary.6", "canary", REPO, "canary", "c2ln", SHA, current=current)["halted"])

    def test_long_notes_are_cut(self):
        m = release.build_manifest("0.1.0", "stable", REPO, "v0.1.0", "c2ln", SHA, notes="x" * 10000)
        self.assertLessEqual(len(m["notes"]), release.NOTES_LIMIT + 4)

    def test_validation_refuses_what_the_app_would_refuse(self):
        good = manifest("0.1.0-canary.5", "canary")
        release.validate_manifest(good, "canary")
        for change in [
            {"rollout_percent": 101},
            {"rollout_percent": "50"},
            {"rollout_percent": True},
            {"halted": "false"},
            {"min_supported": "soon"},
            {"min_supported": 3},
            {"channel": "dev"},
            {"version": "latest"},
            {"platforms": {}},
        ]:
            with self.assertRaises(ReleaseError, msg=change):
                release.validate_manifest({**good, **change})
        with self.assertRaises(ReleaseError):
            release.validate_manifest(good, "stable")
        plain_http = json.loads(json.dumps(good))
        plain_http["platforms"]["windows-x86_64"]["url"] = "http://example.com/a.exe"
        with self.assertRaises(ReleaseError):
            release.validate_manifest(plain_http)


class Guard(unittest.TestCase):
    def test_a_channel_only_moves_forward(self):
        new = manifest("0.1.0-canary.10", "canary")
        self.assertEqual(release.guard(new, None), "newer")
        self.assertEqual(release.guard(new, manifest("0.1.0-canary.9", "canary")), "newer")
        self.assertEqual(release.guard(new, manifest("0.1.0-canary.10", "canary")), "same")
        self.assertEqual(release.guard(new, manifest("0.1.0-canary.11", "canary")), "older")
        self.assertEqual(release.guard(new, manifest("0.2.0-canary.1", "canary")), "older")
        # A broken manifest on the channel is replaced, not obeyed.
        self.assertEqual(release.guard(new, {"version": "latest"}), "newer")
        self.assertEqual(release.guard(new, {}), "newer")


class Promote(unittest.TestCase):
    def release_manifest(self, version="0.2.0"):
        return release.build_manifest(version, "stable", REPO, f"v{version}", "c2ln", SHA, notes="Draft notes", now=NOW)

    def test_a_published_release_starts_at_the_first_rollout_step(self):
        m = release.promote(self.release_manifest(), "v0.2.0", 10, notes="Final notes\n", now=NOW)
        self.assertEqual((m["version"], m["rollout_percent"], m["halted"], m["notes"]), ("0.2.0", 10, False, "Final notes"))
        self.assertTrue(m["platforms"]["windows-x86_64"]["url"].endswith("/releases/download/v0.2.0/segcap_0.2.0_x64-setup.exe"))
        # Empty release notes keep what the build wrote.
        self.assertEqual(release.promote(self.release_manifest(), "v0.2.0", 10, notes=" ")["notes"], "Draft notes")

    def test_a_halted_channel_stays_halted_and_keeps_its_floor(self):
        current = manifest("0.1.0", "stable", tag="v0.1.0", halted=True, min_supported="0.1.0")
        m = release.promote(self.release_manifest(), "v0.2.0", 10, current=current)
        self.assertTrue(m["halted"])
        self.assertEqual(m["min_supported"], "0.1.0")

    def test_the_manifest_must_belong_to_the_tag(self):
        with self.assertRaises(ReleaseError):
            release.promote(self.release_manifest("0.2.0"), "v0.2.1", 10)
        with self.assertRaises(ReleaseError):
            release.promote(self.release_manifest(), "v0.2.0-dev.1", 10)
        with self.assertRaises(ReleaseError):
            release.promote(self.release_manifest(), "channel-stable", 10)
        elsewhere = self.release_manifest()
        elsewhere["platforms"]["windows-x86_64"]["url"] = "https://example.com/segcap_0.2.0_x64-setup.exe"
        with self.assertRaisesRegex(ReleaseError, "different file"):
            release.promote(elsewhere, "v0.2.0", 10)
        with self.assertRaises(ReleaseError):
            release.promote(self.release_manifest(), "v0.2.0", 150)


class Rollout(unittest.TestCase):
    def setUp(self):
        self.current = manifest("0.2.0", "stable", tag="v0.2.0", rollout_percent=10)

    def test_percent_halt_and_resume_touch_nothing_that_is_signed(self):
        for action, kwargs, field, value in [
            ("set-percent", {"percent": "50"}, "rollout_percent", 50),
            ("set-percent", {"percent": " 100% "}, "rollout_percent", 100),
            ("set-percent", {"percent": "0"}, "rollout_percent", 0),
            ("halt", {}, "halted", True),
        ]:
            out = release.rollout(self.current, "stable", action, **kwargs)
            self.assertEqual(out[field], value)
            for kept in ("version", "platforms", "notes", "pub_date", "commit", "channel"):
                self.assertEqual(out[kept], self.current[kept])
        halted = release.rollout(self.current, "stable", "halt")
        self.assertFalse(release.rollout(halted, "stable", "resume")["halted"])
        # The input is left alone.
        self.assertFalse(self.current["halted"])

    def test_bad_input_changes_nothing(self):
        for kwargs in [{"percent": ""}, {"percent": "101"}, {"percent": "-5"}, {"percent": "ten"}, {"percent": "12.5"}]:
            with self.assertRaises(ReleaseError, msg=kwargs):
                release.rollout(self.current, "stable", "set-percent", **kwargs)
        with self.assertRaises(ReleaseError):
            release.rollout(self.current, "stable", "delete")
        with self.assertRaises(ReleaseError):
            release.rollout(self.current, "canary", "halt")

    def test_an_expected_version_protects_against_a_newer_release(self):
        release.rollout(self.current, "stable", "set-percent", percent="50", expect_version="v0.2.0")
        with self.assertRaisesRegex(ReleaseError, "nothing was changed"):
            release.rollout(self.current, "stable", "set-percent", percent="50", expect_version="0.1.9")

    def test_the_supported_floor(self):
        out = release.rollout(self.current, "stable", "set-min-supported", min_supported="v0.1.5")
        self.assertEqual(out["min_supported"], "0.1.5")
        self.assertNotIn("min_supported", release.rollout(out, "stable", "clear-min-supported"))
        for floor in ["0.3.0", "0.1.0-canary.5", "", "soon"]:
            with self.assertRaises(ReleaseError, msg=floor):
                release.rollout(self.current, "stable", "set-min-supported", min_supported=floor)

    def test_describe_says_halted_loudly(self):
        self.assertIn("10 % of installs", release.describe(self.current))
        self.assertIn("HALTED", release.describe(release.rollout(self.current, "stable", "halt")))


class CommandLine(unittest.TestCase):
    def run_main(self, argv, **environ):
        old = dict(os.environ)
        os.environ.update(environ)
        os.environ.pop("GITHUB_OUTPUT", None)
        os.environ.pop("GITHUB_STEP_SUMMARY", None)
        try:
            return release.main(argv)
        finally:
            os.environ.clear()
            os.environ.update(old)

    def test_publish_then_rollout_round_trip(self):
        with tempfile.TemporaryDirectory() as d:
            path = lambda name: os.path.join(d, name)  # noqa: E731
            with open(path("sig"), "w", encoding="utf-8") as f:
                f.write("c2lnbmF0dXJl\n")
            common = ["--channel", "canary", "--repository", REPO, "--release-tag", "canary", "--signature-file", path("sig"), "--commit", SHA]
            # First publish: nothing on the channel yet.
            self.assertEqual(self.run_main(["manifest", "--version", "0.1.0-canary.5", "--current", path("missing.json"), "--out", path("a.json")] + common), 0)
            self.assertEqual(self.run_main(["guard", "--new", path("a.json"), "--current", path("missing.json")]), 0)
            # Halt it.
            self.assertEqual(self.run_main(["rollout", "--current", path("a.json"), "--out", path("halted.json")], INPUT_CHANNEL="canary", INPUT_ACTION="halt"), 0)
            with open(path("halted.json"), encoding="utf-8") as f:
                self.assertTrue(json.load(f)["halted"])
            # The next build stays halted.
            self.assertEqual(self.run_main(["manifest", "--version", "0.1.0-canary.6", "--current", path("halted.json"), "--out", path("b.json")] + common), 0)
            with open(path("b.json"), encoding="utf-8") as f:
                self.assertTrue(json.load(f)["halted"])
            # Reading back: kept, replaced by a release, or changed by hand.
            self.assertEqual(self.run_main(["check", "--wanted", path("halted.json"), "--served", path("halted.json")]), 0)
            self.assertEqual(self.run_main(["check", "--wanted", path("halted.json"), "--served", path("b.json")]), 0)
            self.assertEqual(self.run_main(["check", "--wanted", path("halted.json"), "--served", path("missing.json")]), 1)
            # Bad input is an error exit, not a traceback.
            self.assertEqual(self.run_main(["rollout", "--current", path("a.json"), "--out", path("x.json")], INPUT_CHANNEL="canary", INPUT_ACTION="set-percent", INPUT_PERCENT="lots"), 1)
            self.assertEqual(self.run_main(["rollout", "--current", path("missing.json"), "--out", path("x.json")], INPUT_CHANNEL="canary", INPUT_ACTION="halt"), 1)
            self.assertFalse(os.path.exists(path("x.json")))

    def test_overlay_reads_the_key_from_the_environment(self):
        with tempfile.TemporaryDirectory() as d:
            out = os.path.join(d, "overlay.json")
            self.assertEqual(self.run_main(["overlay", "--version", "0.1.0-canary.5", "--out", out], SEGCAP_UPDATER_PUBKEY=" cHVi "), 0)
            with open(out, encoding="utf-8") as f:
                self.assertEqual(json.load(f)["plugins"]["updater"]["pubkey"], "cHVi")


    def test_signed_reads_the_signature_file(self):
        name = "segcap_0.1.0-canary.5_x64-setup.exe"
        with tempfile.TemporaryDirectory() as d:
            sig = os.path.join(d, name + ".sig")
            argv = ["signed", "--signature-file", sig, "--installer", name, "--version", "0.1.0-canary.5"]
            self.assertEqual(self.run_main(argv), 1)
            with open(sig, "w", encoding="utf-8") as f:
                f.write(signature(f"timestamp:1\tfile:{name}\tversion:0.1.0-canary.5"))
            self.assertEqual(self.run_main(argv), 0)
            self.assertEqual(self.run_main(argv[:-1] + ["0.1.0-canary.6"]), 1)


class Smoke(unittest.TestCase):
    def test_version_line(self):
        ok = smoke.version_line_matches
        self.assertTrue(ok("segcap 0.1.0-canary.57 (canary, 1a2b3c4)\r\n", "0.1.0-canary.57", "canary"))
        self.assertTrue(ok("segcap 0.1.0 (stable)", "0.1.0", "stable"))
        self.assertTrue(ok("segcap 0.1.0 (local build)", "0.1.0", ""))
        self.assertFalse(ok("segcap 0.1.0 (local build)", "0.1.0", "stable"))
        self.assertFalse(ok("segcap 0.1.0-canary.5 (canary)", "0.1.0-canary.57", "canary"))
        self.assertFalse(ok("segcap 0.1.0-canary.57 (dev, 1a2b3c4)", "0.1.0-canary.57", "canary"))
        self.assertFalse(ok("", "0.1.0", "stable"))


if __name__ == "__main__":
    unittest.main()
