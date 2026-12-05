#!/usr/bin/env python3
"""Release helpers for .github/workflows/release.yml and rollout.yml.

Standard library only, so it runs unchanged on the Linux and Windows
runners. Every value that comes from the outside (tag names, workflow
inputs, release notes) arrives through the environment or a file, never
through a shell command line. docs/release.md describes the scheme.

Subcommands:
  plan      decide channel, version and release tag for this run
  overlay   write the Tauri config overlay for the build
  collect   pick the installer out of the bundle folder
  signed    check what a fresh updater signature says it was made for
  manifest  write a channel manifest (latest.json)
  guard     compare a new manifest with the one a channel serves now
  promote   turn a stable release's manifest into the channel manifest
  rollout   change rollout percentage, halt, resume, or the supported floor
  check     confirm a channel manifest still says what rollout wrote
"""

import argparse
import base64
import binascii
import datetime
import json
import os
import re
import shutil
import sys

CHANNELS = ("canary", "dev", "stable")
# The key the updater plugin looks up for a 64-bit Windows NSIS install
# (after the more specific "windows-x86_64-nsis").
PLATFORM = "windows-x86_64"
PRODUCT = "segcap"
# Extra manifest fields read by app/src-tauri/engine/src/update.rs.
POLICY_FIELDS = ("channel", "rollout_percent", "halted", "min_supported")
NOTES_LIMIT = 4000

_SEMVER = re.compile(
    r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)"
    r"(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?"
    r"(?:\+([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?$"
)
_PLAIN = re.compile(r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$")
_STABLE_TAG = re.compile(r"^v((?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*))$")
_DEV_TAG = re.compile(
    r"^v((?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*))-dev\.(0|[1-9]\d*)$"
)


class ReleaseError(Exception):
    """A problem to report to the person running the workflow."""


# --------------------------------------------------------------------------
# Versions
# --------------------------------------------------------------------------


def parse_version(text):
    """(major, minor, patch, prerelease identifiers) or ReleaseError."""
    m = _SEMVER.match(text or "")
    if not m:
        raise ReleaseError(f"{text!r} is not a semantic version")
    pre = m.group(4).split(".") if m.group(4) else []
    for ident in pre:
        if ident.isdigit() and len(ident) > 1 and ident.startswith("0"):
            raise ReleaseError(f"{text!r} has a numeric identifier with a leading zero")
    return int(m.group(1)), int(m.group(2)), int(m.group(3)), pre


def _pre_key(ident):
    # Numeric identifiers sort below alphanumeric ones and by value.
    return (0, int(ident), "") if ident.isdigit() else (1, 0, ident)


def compare_versions(a, b):
    """Semver precedence: -1, 0 or 1. Build metadata is ignored."""
    a_major, a_minor, a_patch, a_pre = parse_version(a)
    b_major, b_minor, b_patch, b_pre = parse_version(b)
    core_a, core_b = (a_major, a_minor, a_patch), (b_major, b_minor, b_patch)
    if core_a != core_b:
        return -1 if core_a < core_b else 1
    if not a_pre or not b_pre:
        # A version without a pre-release tag is the higher one.
        return (not a_pre) - (not b_pre)
    keys_a, keys_b = [_pre_key(i) for i in a_pre], [_pre_key(i) for i in b_pre]
    return (keys_a > keys_b) - (keys_a < keys_b)


def channel_of(version):
    """The channel a version belongs to, as the app decides it."""
    _, _, _, pre = parse_version(version)
    if not pre:
        return "stable"
    if len(pre) == 2 and pre[0] in ("canary", "dev") and pre[1].isdigit():
        return pre[0]
    raise ReleaseError(f"version {version} belongs to no channel")


def read_base_version(conf_path):
    with open(conf_path, encoding="utf-8") as f:
        version = json.load(f).get("version")
    if not isinstance(version, str) or not _PLAIN.match(version):
        raise ReleaseError(
            f"{conf_path}: version must be a plain X.Y.Z, found {version!r}"
        )
    return version


def installer_name(version):
    return f"{PRODUCT}_{version}_x64-setup.exe"


def manifest_url(repository, channel):
    return f"https://github.com/{repository}/releases/download/channel-{channel}/latest.json"


# --------------------------------------------------------------------------
# plan
# --------------------------------------------------------------------------


def plan(env, base):
    """Channel, version and release tag for the event described by `env`."""
    event = env.get("GITHUB_EVENT_NAME", "")
    ref = env.get("GITHUB_REF", "")
    run_number = env.get("GITHUB_RUN_NUMBER", "")
    sha = env.get("GITHUB_SHA", "")
    default_branch = env.get("DEFAULT_BRANCH") or "main"
    if not run_number.isdigit() or int(run_number) < 1:
        raise ReleaseError("GITHUB_RUN_NUMBER is missing")
    if not re.fullmatch(r"[0-9a-f]{40}", sha):
        raise ReleaseError("GITHUB_SHA is missing")
    on_default = ref == f"refs/heads/{default_branch}"
    tag_made_here = False

    if event == "push" and on_default:
        channel = "canary"
    elif event == "push" and ref.startswith("refs/tags/"):
        tag = ref[len("refs/tags/"):]
        stable, dev = _STABLE_TAG.match(tag), _DEV_TAG.match(tag)
        if stable:
            channel, version = "stable", stable.group(1)
        elif dev:
            channel, version = "dev", tag[1:]
        else:
            raise ReleaseError(
                f"tag {tag!r} is neither vX.Y.Z (stable) nor vX.Y.Z-dev.N (dev)"
            )
        tagged_base = (stable or dev).group(1)
        if tagged_base != base:
            raise ReleaseError(
                f"tag {tag} does not match version {base} in tauri.conf.json; "
                "bump the version in a commit first, then tag that commit"
            )
        release_tag = tag
    elif event == "workflow_dispatch":
        channel = env.get("INPUT_CHANNEL", "")
        if channel not in ("canary", "dev"):
            raise ReleaseError(
                "a manual run builds canary or dev; stable releases are cut by pushing a vX.Y.Z tag"
            )
        # A build from another branch would be signed with the same key
        # and offered to a whole channel. The signing environment is meant
        # to accept only the default branch and version tags; refusing
        # here says why, and before anything is built.
        if not on_default:
            raise ReleaseError(
                f"a manual run builds from {default_branch} only; run the workflow on that "
                "branch, or push a vX.Y.Z-dev.N tag to build a dev release of another commit"
            )
    else:
        raise ReleaseError(f"nothing to release for event {event!r} on {ref!r}")

    if channel == "canary":
        version = f"{base}-canary.{run_number}"
        release_tag = "canary"
    elif channel == "dev" and event == "workflow_dispatch":
        version = f"{base}-dev.{run_number}"
        release_tag = f"v{version}"
        tag_made_here = True

    assert channel_of(version) == channel
    return {
        "channel": channel,
        "version": version,
        "release_tag": release_tag,
        "tag_made_here": "true" if tag_made_here else "false",
        "short_sha": sha[:7],
        "installer": installer_name(version),
    }


# --------------------------------------------------------------------------
# overlay
# --------------------------------------------------------------------------


def overlay(version, pubkey=""):
    """The JSON merged over tauri.conf.json for a release build.

    The version, and the updater public key when the build is to update
    itself. Nothing about signing: the build job holds no key, so the
    bundler is never asked for updater artifacts or code signing. Both
    signatures are made afterwards, in the sign job.
    """
    parse_version(version)
    conf = {"version": version}
    if pubkey:
        conf["plugins"] = {"updater": {"pubkey": pubkey}}
    return conf


# --------------------------------------------------------------------------
# collect, signed
# --------------------------------------------------------------------------


def collect(bundle_dir, version, out_dir):
    """Copies the one installer to `out_dir`; returns its name."""
    expected = installer_name(version)
    found = sorted(n for n in os.listdir(bundle_dir) if n.lower().endswith("-setup.exe"))
    if found != [expected]:
        raise ReleaseError(
            f"expected exactly {expected} in {bundle_dir}, found {found or 'nothing'}"
        )
    os.makedirs(out_dir, exist_ok=True)
    shutil.copy2(os.path.join(bundle_dir, expected), os.path.join(out_dir, expected))
    return expected


def signed_fields(signature):
    """The `key:value` fields of a Tauri updater signature's trusted comment.

    `signature` is the contents of a `.sig` file: the base64 of a minisign
    signature, whose third line is
    `trusted comment: timestamp:<t>\tfile:<name>\tversion:<version>`.
    This reads what the signature says; it verifies nothing. The
    cryptographic check is `segcap-verify-update`, in a later job.
    """
    try:
        text = base64.b64decode(signature.strip(), validate=True).decode("utf-8")
    except (binascii.Error, UnicodeDecodeError):
        raise ReleaseError("the signature file is not the base64 of a minisign signature")
    prefix = "trusted comment: "
    comments = [line[len(prefix):] for line in text.splitlines() if line.startswith(prefix)]
    if len(comments) != 1:
        raise ReleaseError("the signature has no trusted comment")
    fields = {}
    for field in comments[0].split("\t"):
        key, sep, value = field.partition(":")
        if sep:
            fields[key] = value
    return fields


def check_signed(signature, installer, version):
    """Refuses a signature that does not name `installer` and `version`.

    The app requires the signed version (`requireSignedVersion`): a
    signature made without `--app-version` could never be installed.
    """
    fields = signed_fields(signature)
    if "version" not in fields:
        raise ReleaseError(
            "the signature names no version; sign with `tauri signer sign --app-version`"
        )
    if fields["version"] != version:
        raise ReleaseError(
            f"the signature was made for version {fields['version']}, not {version}"
        )
    if fields.get("file") != installer:
        raise ReleaseError(
            f"the signature was made for the file {fields.get('file')!r}, not {installer}"
        )
    return fields


# --------------------------------------------------------------------------
# manifest
# --------------------------------------------------------------------------


def _clean_notes(notes):
    notes = (notes or "").replace("\r\n", "\n").strip()
    if len(notes) > NOTES_LIMIT:
        notes = notes[:NOTES_LIMIT].rstrip() + "\n..."
    return notes


def _percent(value):
    if isinstance(value, bool) or not isinstance(value, int) or not 0 <= value <= 100:
        raise ReleaseError("the rollout percentage must be a whole number from 0 to 100")
    return value


def validate_manifest(manifest, channel=None):
    """Raises ReleaseError unless `manifest` is one the app will accept."""
    if not isinstance(manifest, dict):
        raise ReleaseError("the manifest is not a JSON object")
    version = manifest.get("version")
    if not isinstance(version, str):
        raise ReleaseError("the manifest has no version")
    found = channel_of(version)
    if manifest.get("channel") != found:
        raise ReleaseError(
            f"the manifest says channel {manifest.get('channel')!r} but version {version} is {found}"
        )
    if channel is not None and found != channel:
        raise ReleaseError(f"the manifest is for {found}, not {channel}")
    _percent(manifest.get("rollout_percent"))
    if not isinstance(manifest.get("halted"), bool):
        raise ReleaseError("the manifest's halted is not true or false")
    floor = manifest.get("min_supported")
    if floor is not None:
        if not isinstance(floor, str):
            raise ReleaseError("the manifest's min_supported is not a string")
        parse_version(floor)
    entry = (manifest.get("platforms") or {}).get(PLATFORM)
    if not isinstance(entry, dict):
        raise ReleaseError(f"the manifest has no {PLATFORM} entry")
    url, signature = entry.get("url"), entry.get("signature")
    if not isinstance(url, str) or not url.startswith("https://"):
        raise ReleaseError("the bundle address is not an https address")
    if not isinstance(signature, str) or not signature.strip():
        raise ReleaseError("the manifest carries no signature; an unsigned update is never published")
    return manifest


def build_manifest(
    version,
    channel,
    repository,
    release_tag,
    signature,
    commit,
    notes="",
    rollout_percent=100,
    current=None,
    now=None,
):
    """A channel manifest for `version`.

    `current` is the manifest the channel serves now, if any. A halt and the
    supported floor belong to the channel, not to one version, so they carry
    over: a build published while the channel is halted stays halted until
    someone resumes it.
    """
    if channel not in CHANNELS:
        raise ReleaseError(f"unknown channel {channel!r}")
    if channel_of(version) != channel:
        raise ReleaseError(f"version {version} does not belong to the {channel} channel")
    signature = (signature or "").strip()
    if not signature:
        raise ReleaseError("no signature: an unsigned update is never published")
    now = now or datetime.datetime.now(datetime.timezone.utc)
    manifest = {
        "version": version,
        "notes": _clean_notes(notes),
        "pub_date": now.strftime("%Y-%m-%dT%H:%M:%SZ"),
        "platforms": {
            PLATFORM: {
                "signature": signature,
                "url": f"https://github.com/{repository}/releases/download/{release_tag}/{installer_name(version)}",
            }
        },
        "channel": channel,
        "rollout_percent": _percent(rollout_percent),
        "halted": False,
        "commit": commit,
    }
    if current:
        manifest["halted"] = current.get("halted") is True
        if isinstance(current.get("min_supported"), str):
            parse_version(current["min_supported"])
            manifest["min_supported"] = current["min_supported"]
    return validate_manifest(manifest, channel)


# --------------------------------------------------------------------------
# guard
# --------------------------------------------------------------------------


def guard(new, current):
    """How `new` relates to what the channel serves: newer, same or older.

    A channel manifest only ever moves forward. Clients refuse older
    versions anyway; this keeps a slow run from overwriting a newer build
    and a mistyped tag from being announced.
    """
    if not current:
        return "newer"
    try:
        order = compare_versions(new["version"], current.get("version"))
    except ReleaseError:
        # What is there cannot be read as a manifest: replace it.
        return "newer"
    return ("older", "same", "newer")[order + 1]


# --------------------------------------------------------------------------
# promote
# --------------------------------------------------------------------------


def promote(release_manifest, tag, rollout_percent, notes=None, current=None, now=None):
    """The stable channel manifest for a release that was just published."""
    m = _STABLE_TAG.match(tag or "")
    if not m:
        raise ReleaseError(f"{tag!r} is not a stable release tag")
    validate_manifest(release_manifest, "stable")
    if release_manifest["version"] != m.group(1):
        raise ReleaseError(
            f"the release's manifest is for {release_manifest['version']}, not {m.group(1)}"
        )
    expected = f"/releases/download/{tag}/{installer_name(m.group(1))}"
    if not release_manifest["platforms"][PLATFORM]["url"].endswith(expected):
        raise ReleaseError("the release's manifest points at a different file")
    now = now or datetime.datetime.now(datetime.timezone.utc)
    manifest = dict(release_manifest)
    manifest["pub_date"] = now.strftime("%Y-%m-%dT%H:%M:%SZ")
    manifest["rollout_percent"] = _percent(rollout_percent)
    manifest["halted"] = bool(current and current.get("halted") is True)
    manifest.pop("min_supported", None)
    if current and isinstance(current.get("min_supported"), str):
        manifest["min_supported"] = current["min_supported"]
    if notes is not None and notes.strip():
        manifest["notes"] = _clean_notes(notes)
    return validate_manifest(manifest, "stable")


# --------------------------------------------------------------------------
# rollout
# --------------------------------------------------------------------------

ROLLOUT_ACTIONS = ("set-percent", "halt", "resume", "set-min-supported", "clear-min-supported")


def rollout(manifest, channel, action, percent="", expect_version="", min_supported=""):
    """A copy of `manifest` with one rollout field changed.

    Only fields outside the signed bundle are touched: version, address and
    signature stay exactly as they were published.
    """
    validate_manifest(manifest, channel)
    if action not in ROLLOUT_ACTIONS:
        raise ReleaseError(f"unknown action {action!r}")
    expect_version = (expect_version or "").strip().lstrip("v")
    if expect_version and expect_version != manifest["version"]:
        raise ReleaseError(
            f"the {channel} channel serves {manifest['version']}, not {expect_version}; nothing was changed"
        )
    out = json.loads(json.dumps(manifest))
    if action == "set-percent":
        text = (percent or "").strip().rstrip("%").strip()
        if not text.isdigit():
            raise ReleaseError("set-percent needs a whole number from 0 to 100")
        out["rollout_percent"] = _percent(int(text))
    elif action == "halt":
        out["halted"] = True
    elif action == "resume":
        out["halted"] = False
    elif action == "set-min-supported":
        floor = (min_supported or "").strip().lstrip("v")
        if channel_of(floor) != channel:
            raise ReleaseError(f"{floor} is not a {channel} version")
        if compare_versions(floor, manifest["version"]) > 0:
            raise ReleaseError(
                f"the supported floor {floor} is above the published version {manifest['version']}"
            )
        out["min_supported"] = floor
    elif action == "clear-min-supported":
        out.pop("min_supported", None)
    return validate_manifest(out, channel)


def policy_of(manifest):
    return {k: manifest.get(k) for k in ("version",) + POLICY_FIELDS}


def describe(manifest):
    """One paragraph for the run summary."""
    state = "HALTED: no install takes updates from this channel" if manifest.get("halted") else (
        f"rolling out to {manifest.get('rollout_percent')} % of installs"
    )
    floor = manifest.get("min_supported")
    return (
        f"channel {manifest.get('channel')}: version {manifest.get('version')}, {state}"
        + (f", installs older than {floor} update at once" if floor else "")
    )


# --------------------------------------------------------------------------
# Command line
# --------------------------------------------------------------------------


def _read_json(path):
    """The JSON in `path`, or None if the file is missing or empty."""
    if not path or not os.path.isfile(path) or os.path.getsize(path) == 0:
        return None
    with open(path, encoding="utf-8") as f:
        try:
            return json.load(f)
        except ValueError as e:
            raise ReleaseError(f"{path} is not JSON ({e})") from e


def _read_text(path):
    if not path or not os.path.isfile(path):
        return ""
    with open(path, encoding="utf-8", errors="replace") as f:
        return f.read()


def _write_json(path, value):
    with open(path, "w", encoding="utf-8", newline="\n") as f:
        json.dump(value, f, indent=2, ensure_ascii=False)
        f.write("\n")


def _set_outputs(values):
    lines = []
    for key, value in values.items():
        value = str(value)
        if "\n" in value or "\r" in value:
            raise ReleaseError(f"output {key} spans lines")
        lines.append(f"{key}={value}")
    path = os.environ.get("GITHUB_OUTPUT")
    if path:
        with open(path, "a", encoding="utf-8", newline="\n") as f:
            f.write("\n".join(lines) + "\n")
    print("\n".join(lines))


def _summary(text):
    path = os.environ.get("GITHUB_STEP_SUMMARY")
    if path:
        with open(path, "a", encoding="utf-8", newline="\n") as f:
            f.write(text + "\n")
    print(text)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest="command", required=True)

    p = sub.add_parser("plan")
    p.add_argument("--conf", required=True)

    p = sub.add_parser("overlay")
    p.add_argument("--version", required=True)
    p.add_argument("--out", required=True)

    p = sub.add_parser("collect")
    p.add_argument("--bundle-dir", required=True)
    p.add_argument("--version", required=True)
    p.add_argument("--out-dir", required=True)

    p = sub.add_parser("signed")
    p.add_argument("--signature-file", required=True)
    p.add_argument("--installer", required=True)
    p.add_argument("--version", required=True)

    p = sub.add_parser("manifest")
    p.add_argument("--version", required=True)
    p.add_argument("--channel", required=True)
    p.add_argument("--repository", required=True)
    p.add_argument("--release-tag", required=True)
    p.add_argument("--signature-file", required=True)
    p.add_argument("--commit", required=True)
    p.add_argument("--notes-file")
    p.add_argument("--rollout-percent", type=int, default=100)
    p.add_argument("--current")
    p.add_argument("--out", required=True)

    p = sub.add_parser("guard")
    p.add_argument("--new", required=True)
    p.add_argument("--current")

    p = sub.add_parser("promote")
    p.add_argument("--release-manifest", required=True)
    p.add_argument("--rollout-percent", type=int, required=True)
    p.add_argument("--notes-file")
    p.add_argument("--current")
    p.add_argument("--out", required=True)

    p = sub.add_parser("rollout")
    p.add_argument("--current", required=True)
    p.add_argument("--out", required=True)

    p = sub.add_parser("check")
    p.add_argument("--wanted", required=True)
    p.add_argument("--served", required=True)

    args = parser.parse_args(argv)
    env = os.environ
    try:
        if args.command == "plan":
            result = plan(env, read_base_version(args.conf))
            _set_outputs(result)
            _summary(
                f"Release plan: **{result['channel']}** build, version `{result['version']}`, "
                f"commit `{result['short_sha']}`."
            )
        elif args.command == "overlay":
            _write_json(
                args.out,
                overlay(args.version, pubkey=env.get("SEGCAP_UPDATER_PUBKEY", "").strip()),
            )
            print(f"wrote {args.out}")
        elif args.command == "collect":
            print("collected " + collect(args.bundle_dir, args.version, args.out_dir))
        elif args.command == "signed":
            signature = _read_text(args.signature_file)
            if signature is None:
                raise ReleaseError(f"{args.signature_file} was not written")
            fields = check_signed(signature, args.installer, args.version)
            print(f"signature names {fields['file']}, version {fields['version']}")
        elif args.command == "manifest":
            manifest = build_manifest(
                args.version,
                args.channel,
                args.repository,
                args.release_tag,
                _read_text(args.signature_file),
                args.commit,
                notes=_read_text(args.notes_file),
                rollout_percent=args.rollout_percent,
                current=_read_json(args.current),
            )
            _write_json(args.out, manifest)
            print(describe(manifest))
        elif args.command == "guard":
            new, current = _read_json(args.new), _read_json(args.current)
            verdict = guard(validate_manifest(new), current)
            _set_outputs(
                {"verdict": verdict, "served": (current or {}).get("version", "") or "nothing"}
            )
        elif args.command == "promote":
            manifest = promote(
                _read_json(args.release_manifest),
                env.get("RELEASE_TAG", ""),
                args.rollout_percent,
                notes=_read_text(args.notes_file),
                current=_read_json(args.current),
            )
            _write_json(args.out, manifest)
            print(describe(manifest))
        elif args.command == "rollout":
            channel = env.get("INPUT_CHANNEL", "")
            if channel not in CHANNELS:
                raise ReleaseError(f"unknown channel {channel!r}")
            current = _read_json(args.current)
            if current is None:
                raise ReleaseError(f"the {channel} channel has no manifest yet")
            manifest = rollout(
                current,
                channel,
                env.get("INPUT_ACTION", ""),
                percent=env.get("INPUT_PERCENT", ""),
                expect_version=env.get("INPUT_VERSION", ""),
                min_supported=env.get("INPUT_MIN_SUPPORTED", ""),
            )
            _write_json(args.out, manifest)
            _set_outputs({"changed": "false" if manifest == current else "true"})
            _summary("Before: " + describe(current) + "\n\nAfter: " + describe(manifest))
        elif args.command == "check":
            wanted, served = _read_json(args.wanted), _read_json(args.served)
            if served is None:
                raise ReleaseError("the channel manifest cannot be read back")
            if policy_of(wanted) == policy_of(served):
                _set_outputs({"state": "kept"})
            elif wanted.get("version") != served.get("version"):
                # A release was published while this ran.
                _set_outputs({"state": "replaced"})
            else:
                _set_outputs({"state": "changed"})
    except ReleaseError as e:
        # An annotation in the workflow log, then a failing exit code.
        text = str(e).replace("%", "%25").replace("\r", " ").replace("\n", " ")
        print(f"::error title=release::{text}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
