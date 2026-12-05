# Releasing the Windows app

How the recorder (`app/`) is built, signed, published, rolled out, halted
and verified. The workflows are `.github/workflows/release.yml` and
`.github/workflows/rollout.yml`; the helpers they call are in
`scripts/release/`; the app side is `app/src-tauri/engine/src/update.rs`
(decisions, tested) and `app/src-tauri/src/updater.rs` (glue).

Until the keys under [Secrets and variables](#secrets-and-variables)
exist, every run still builds and smoke-tests an installer and keeps it as
a workflow artifact, but signs and publishes nothing.

## Channels

| Channel | Built from | Version | Files | Who gets it |
| --- | --- | --- | --- | --- |
| canary | every push to `main`, after the checks pass | `X.Y.Z-canary.N` | rolling pre-release `canary` | every canary install |
| dev | tags `vX.Y.Z-dev.N`, or a manual run on `main` with channel `dev` | `X.Y.Z-dev.N` | pre-release `vX.Y.Z-dev.N` | every dev install |
| stable | tags `vX.Y.Z` | `X.Y.Z` | release `vX.Y.Z`, created as a draft | staged, from 10 % |

A build belongs to exactly one channel. The channel is baked into the
program at build time and shown under Settings, About. An install follows
its channel until a different channel's installer is installed over it;
the app never switches channel by itself, and refuses an update whose
version belongs to another channel.

Each channel has one update manifest at an address that never changes:

```
https://github.com/roshanasingh4/segcap/releases/download/channel-canary/latest.json
https://github.com/roshanasingh4/segcap/releases/download/channel-dev/latest.json
https://github.com/roshanasingh4/segcap/releases/download/channel-stable/latest.json
```

These are assets of three small rolling pre-releases (`channel-canary`,
`channel-dev`, `channel-stable`) that hold nothing else. The manifest
points at the installer in the release that holds the files.

Every published build has, in its release:

- `segcap_<version>_x64-setup.exe`: the NSIS installer. It is also the
  update bundle: Tauri 2 updates an NSIS install by running the new
  installer.
- `segcap_<version>_x64-setup.exe.sig`: the updater signature of that file.
- `SHA256SUMS`: checksums of the two files above.
- `latest.json`: the manifest as it was built for this version.

and a build provenance attestation stored by GitHub
(see [Verifying a download](#verifying-a-download)).

## Version scheme

`app/src-tauri/tauri.conf.json` holds the base version, always a plain
`X.Y.Z`. The workflow lays the release version over it; nothing else in
the repository changes per build.

| Channel | Version | Example |
| --- | --- | --- |
| canary | `<base>-canary.<run number of the release workflow>` | `0.1.0-canary.57` |
| dev, tag | the tag without `v`; its `X.Y.Z` must equal the base | `0.2.0-dev.3` |
| dev, manual run | `<base>-dev.<run number>`; the workflow creates the tag | `0.2.0-dev.61` |
| stable | the tag without `v`; must equal the base | `0.2.0` |

Why this shape:

- **Order.** The updater compares versions by semantic version precedence.
  Numeric pre-release identifiers compare as numbers, so `canary.9` is
  older than `canary.10`, and the run number only grows. A bump of the base
  version also sorts above every earlier canary of the old base.
- **No build metadata, so no commit hash in the version.** Semantic
  versioning ignores everything after `+` when ordering, a `+` is awkward
  in file names and addresses, and the NSIS bundler only accepts numeric
  build metadata (it becomes the fourth field of the Windows version).
  The commit is recorded elsewhere: in the manifest (`commit`), in the
  program (`segcap-app --version` and Settings, About) and in the
  attestation.
- **Windows version resource.** The numeric file version of the program
  is `X.Y.Z.0`; the full version is in the `ProductVersion` string and in
  the uninstall entry (`DisplayVersion`). The smoke test checks both.
- **The channel is in the version.** `-canary.N` is canary, `-dev.N` is
  dev, no suffix is stable. The updater signature covers the version (see
  [Trust model](#trust-model)), so a bundle cannot be moved to another
  channel by editing a manifest.

After a stable release, bump the base version in `tauri.conf.json` (and,
to keep them in step, `app/package.json` and the two `Cargo.toml` files
under `app/src-tauri`) so that later canaries are `0.3.0-canary.N` and not
pre-releases of a version that is already out. Canary installs update
either way; the name would just be misleading.

Two things to know about the numbers:

- The run number belongs to the workflow file. If `release.yml` is ever
  renamed or recreated, it starts again at 1 and new canaries would sort
  below old ones. Bump the base version in the same change.
- Dev versions from tags and from manual runs share one sequence per base
  version. The workflow refuses to publish a version that is not newer
  than what the channel serves, so after a manual run numbered 61, the
  next tag for that base must be `dev.62` or higher. Pick one style per
  base version.

## How a run works

```
plan -> checks -> build -> smoke -> sign -> verify -> attest -> publish
                                                                promote   (stable only, when the draft is published)
```

- **plan** decides channel, version and release tag, and first runs the
  helper's own tests (`scripts/release/test_release.py`).
- **checks** is `ci.yml`, called as a reusable workflow. A release is
  gated on the checks of exactly the commit it is built from, in the same
  run, for pushes, tags and manual runs alike. The alternative, starting
  from `workflow_run` when a separate CI run finishes, cannot gate tags
  (no CI run exists for a tag), runs with the workflow file of the default
  branch instead of the commit being released, and needs careful filtering
  because pull request runs from forks also raise it.
- **build** (Windows) compiles the app and bundles the NSIS installer
  with `tauri build`, unsigned. This is where third-party code runs: npm
  packages, cargo build scripts, the bundler and the installer compiler it
  downloads. The job is given no secret and does not reference the
  environment that holds the keys. It hands on two artifacts: the
  installer (`segcap-installer-unsigned`) with its SHA-256 as a job
  output, and the signature checking tool for the verify job.
- **smoke** (a second, clean Windows machine) runs
  `scripts/release/smoke.py` on that installer: silent install, version in
  the uninstall entry and in the program's version resource,
  `segcap-app --version`, start the program and require it to still be
  running after ten seconds, silent uninstall, nothing left behind.
  Nothing is signed, attested or published if it fails, so no valid update
  signature ever exists for a build that failed it.
- **sign** (a third Windows machine, environment `release`) is the only
  job that holds signing keys. See [The sign job](#the-sign-job).
- **verify** (a fourth machine, no secrets) checks the result the way the
  app will: `segcap-verify-update`, built by the build job, verifies the
  signed installer against the public key that was baked into this very
  build, and that the signature binds this version. A key pair that does
  not match would ship a program that can never update again. Without
  code signing it also requires the installer to be byte for byte the one
  the smoke test ran; with code signing it requires a valid Authenticode
  signature instead.
- **attest** records build provenance for the installer.
- **publish** uploads the files and, for canary and dev, moves the channel
  manifest. For stable it creates a draft release with generated notes
  and stops.
- **promote** runs when a person publishes that draft: it checks the
  release's files against `SHA256SUMS` and moves the stable channel to the
  release at the first rollout step.

Publishing is serialized per channel, and a channel manifest only ever
moves to a newer version. A canary run that finishes after a newer one
ends with a notice and publishes nothing; for dev and stable the same
situation is an error, because it means a tag was mistyped.

Permissions are granted per job: only `publish` and `promote` can write
releases, only `attest` can mint attestations, only `sign` sees signing
keys, and `build`, `smoke` and `verify` can at most read the repository.
There is no `pull_request_target` trigger, and text that people write (tag
names, workflow inputs, release notes) reaches scripts only through
environment variables. Every third-party action in every workflow
(`release.yml`, `rollout.yml`, `ci.yml`, `runner-probe.yml`) is pinned to
a full commit id, with the version in a comment, and the same action has
the same commit everywhere; the toolchain action is pinned to the commit
of its `1.97.0` branch. The only `uses:` without a commit id is
`release.yml` calling `ci.yml` from the same repository at the same
commit. Checkouts do not leave the workflow token in the git
configuration.

### Checks on main

`release.yml` is the workflow that runs on every push to `main`. `ci.yml`
has no push trigger of its own: it runs for pull requests, by hand, and as
the `checks` job of every release run. So a commit on `main` is checked
once, and a canary is built only if the checks pass. The one other
workflow a push to `main` can start is `runner-probe.yml`, and only when
that push changes `runner-probe.yml` itself: it reports what a hosted
Windows runner can capture, checks nothing and gates nothing.

A failing check on `main` shows as a failed run of the **release**
workflow, with the failing job named `checks / <job>` (for example
`checks / rust (windows-latest)`); `build` and everything after it are
skipped. There is no separate "ci" run on `main` to look for, and a
status badge for `main` has to point at `release.yml`, not `ci.yml`.

### Two pushes close together

Each push to `main` starts its own release run with its own checks. Runs
do not cancel each other and do not wait for each other: only pull
request runs of `ci.yml` cancel an earlier run of the same pull request.
(The concurrency group of the checks is made of the workflow, the ref, the
channel and, outside pull requests, the run id, so a manual dev run on
`main` and a canary of the same commit do not collide either.)

Both runs build, test and sign. They meet at **publish**, which runs one
at a time per channel:

- If the older run publishes first, the newer one publishes after it and
  the channel ends on the newer build.
- If the newer run publishes first, the older one finds the channel
  already ahead and ends green with the notice "Superseded" without
  publishing.
- GitHub keeps at most one job waiting per concurrency group. With three
  or more runs waiting to publish at once, an older waiting publish job is
  cancelled in favour of the newest, and that run shows as cancelled. For
  canary that changes nothing: the newest build is the one that counts.
  For dev it means a tag pushed in a burst may need "Re-run failed jobs"
  once the others are through.

Canary version numbers follow the run number, so "newer" always means the
later push.

### The sign job

Signing is a job of its own so that nothing that ran during the build can
reach a key. The build job could not leak or misuse a key even if a
dependency were malicious, because it never has one. What the sign job
does, and does not do:

- It runs on a fresh machine and checks out only `scripts/release` (the
  helpers, standard-library Python, and one lockfile).
- It installs one tool: the Tauri CLI, at the exact version and checksums
  in `scripts/release/signer/package-lock.json`, with
  `npm ci --ignore-scripts`. The CLI's packages are prebuilt programs. It
  does not run `npm ci` for the app and does not compile this repository.
  (With Azure Trusted Signing it also compiles `trusted-signing-cli`, at a
  pinned version with its own lockfile, before any secret is in reach.)
- It downloads the installer and checks it against the SHA-256 the build
  job reported, and that the artifact holds nothing else. The installer
  is data here: it is signed, never started.
- If code signing is configured, it puts the Authenticode signature on
  the installer first. That changes the file.
- Then it writes the updater signature over the final bytes:
  `tauri signer sign --app-version <version> <installer>`. `--app-version`
  puts the version into the signature's trusted comment
  (`timestamp:<t>`, `file:<name>`, `version:<version>`, tab separated),
  which the signature covers. It is what `tauri bundle` writes when the
  bundler signs.
- It checks that the fresh signature names this file and this version
  (`release.py signed`) and uploads installer and signature as
  `segcap-installer`.

What this does not protect against: a compromised build job can still
produce a malicious installer, and the sign job would sign it. Isolation
keeps the *keys* from third-party code; it does not vouch for the bytes.
That is what the checks, the lockfiles (`npm ci`, `cargo --locked`) and
the provenance attestation are for. And the code signing step covers the
installer only, see [SmartScreen and code signing](#smartscreen-and-code-signing).

## Cutting a release

### Canary

Merge to `main`. Nothing else. The rolling `canary` pre-release always
holds the newest build and the one before it.

A canary can also be rebuilt by hand: Actions, release, Run workflow, on
`main`, channel `canary`.

The `canary` tag is moved to the commit of each published build with a
forced update of the tag. That fails if the repository protects tags (a
tag ruleset or tag protection that covers `canary`) or uses immutable
releases. The step then only warns: the build is still published and
installs still update, but the tag, and the commit the release page shows
for it, stay at an older commit. The commit a canary was really built from
is always in its manifest (`commit`), in its release notes and in its
attestation. If you protect tags, leave `canary` and `channel-*` out of
the rule (protect `v*`), and do not turn on immutable releases: the
rolling `canary` release and the three `channel-*` releases are rewritten
by design.

### Dev

Either tag a commit whose base version matches:

```sh
git tag v0.2.0-dev.1 <commit>
git push origin v0.2.0-dev.1
```

or run the workflow by hand on `main` with channel `dev`; it then numbers
the build itself and creates the tag `v<base>-dev.<run number>`. A manual
run on any other branch is refused in the plan job, before anything is
built: to make a dev release of a commit that is not on `main`, tag it.

### Stable

1. Make sure `app/src-tauri/tauri.conf.json` says the version you are
   about to release, on `main`.
2. Tag that commit and push the tag:

   ```sh
   git tag v0.2.0 <commit>
   git push origin v0.2.0
   ```

3. The run ends with a **draft** release `v0.2.0` holding the installer,
   signature, checksums and manifest, with generated notes. Nothing is
   public yet and no install is offered anything.
4. Download the installer from the draft and try it. Edit the notes: the
   app shows them, as plain text, next to "Install and restart".
5. Publish the draft. `promote` then points the stable channel at it for
   10 % of installs (repository variable `STABLE_INITIAL_ROLLOUT` changes
   the first step).
6. Raise the percentage as confidence grows, see below.
7. Bump the base version on `main`.

Re-running a failed stable run replaces the files of the draft. Once the
release is published its files are never replaced: cut a new version.

## Rollout and halt

A channel manifest is Tauri's update JSON plus fields that the updater
plugin ignores and segcap reads:

```json
{
  "version": "0.2.0",
  "notes": "...",
  "pub_date": "2026-01-01T00:00:00Z",
  "platforms": {
    "windows-x86_64": {
      "signature": "<contents of the .sig file>",
      "url": "https://github.com/roshanasingh4/segcap/releases/download/v0.2.0/segcap_0.2.0_x64-setup.exe"
    }
  },
  "channel": "stable",
  "rollout_percent": 10,
  "halted": false,
  "min_supported": "0.1.4",
  "commit": "<full commit id>"
}
```

How an install decides, in this order (`decide` in
`app/src-tauri/engine/src/update.rs`):

1. The offered version must belong to the install's channel, and the
   manifest's `channel`, if present, must name it. Otherwise: refused.
2. The offered version must be newer. Equal: up to date. Older: refused,
   whatever else the manifest says.
3. `halted: true`: nobody takes anything.
4. If the install is older than `min_supported`, it takes the update now,
   regardless of the percentage. This is the lever for "everyone below
   this version must move".
5. Otherwise the install computes a bucket from 0 to 99, the SHA-256 of
   its install id and the offered version, and takes the update if
   `bucket < rollout_percent`.

The install id is a random UUID created on first use and kept in
`update.json` next to the settings. It is not the device id, has nothing
to do with the device token, and is never sent anywhere: the percentage is
applied on the client. Because the version is part of the hash, a
different tenth of installs goes first each release; for one release,
raising the percentage only adds installs.

A field that is missing means no restriction. A field that is present but
malformed makes the app refuse the manifest, so a typo cannot release an
update that was meant to be held.

Change the fields with the `rollout` workflow (Actions, rollout, Run
workflow), or from a terminal:

```sh
# 10 % -> 50 % -> everyone. `version` is optional and makes the run
# refuse if the channel serves something else by now.
gh workflow run rollout.yml -f channel=stable -f action=set-percent -f percent=50 -f version=0.2.0
gh workflow run rollout.yml -f channel=stable -f action=set-percent -f percent=100

# Stop a channel, and let it go again.
gh workflow run rollout.yml -f channel=stable -f action=halt
gh workflow run rollout.yml -f channel=stable -f action=resume

# Installs older than this take the current version at once.
gh workflow run rollout.yml -f channel=stable -f action=set-min-supported -f min_supported=0.1.4
gh workflow run rollout.yml -f channel=stable -f action=clear-min-supported
```

The workflow rewrites only `rollout_percent`, `halted` and
`min_supported`. Version, address and signature stay exactly as published,
so nothing needs to be signed again.

What a halt does and does not do:

- It belongs to the channel, not to one version. A build published while
  the channel is halted is published halted, and stays held until
  `resume`. So does the supported floor. The percentage belongs to one
  version and starts again with each release (100 for canary and dev, the
  first step for stable).
- It reaches an install at its next check: installs ask 45 to 105 seconds
  after launch and then every four to five hours. An install that has
  already downloaded the update but not yet installed it drops the
  download when it sees the halt.
- A downloaded update is never installed on the strength of an old
  answer. Immediately before the installer runs, on "Install and restart"
  and on quit alike, the app asks the channel again and installs only if
  the manifest still offers exactly that version to it: not halted, still
  inside the rollout percentage (or below `min_supported`), not replaced.
  If the channel cannot be reached in ten seconds, nothing is installed:
  the app is safe rather than current. On "Install and restart" the
  download is kept and the window says why; on quit the app just quits
  and the download happens again after the next launch. So a halt also
  holds for installs that were offline when it was set.
- It does not remove a version that is already installed. See Rollback.
- The halt does not wait behind a running release. Instead the workflow
  reads the manifest back after 20 seconds. If a release replaced it in
  that moment, a halt is applied again to the new manifest; any other
  action fails and asks to be run again.
- Replacing a release asset is a delete followed by an upload. For a
  moment the manifest address answers 404; installs treat that as a failed
  check and ask again 20 minutes later.

To see what a channel serves:

```sh
curl -sL https://github.com/roshanasingh4/segcap/releases/download/channel-stable/latest.json
```

## Rollback

Installs never go back to an older version, and a channel manifest never
moves to an older version. That is deliberate (see Trust model). Rolling
back therefore means rolling forward:

1. **Halt the channel** so nobody else takes the bad version.
2. **Fix or revert on `main`**, bump the base version if the bad one was a
   stable release, and release it as a higher version. A revert released
   as `0.2.1` is a perfectly good rollback of `0.2.0`.
3. **Resume** the channel. Installs that took the bad version update to
   the fix; installs that never took it go straight to the fix.
4. If the bad version must not keep running anywhere, set `min_supported`
   to the fixed version so that every older install updates at once
   instead of waiting for its rollout bucket.

For a canary the same happens by itself: the next push to `main` is a
higher version. Halt first if the breakage is serious.

Someone who needs the previous version right now can uninstall and run an
older installer by hand; recordings and settings are kept by the
uninstaller. On the same channel that install will then be offered the
current version again.

## Secrets and variables

Names only; values never belong in the repository, in an issue or in a
workflow log.

Secrets go into the **environment `release`**, not into the repository's
secrets. Variables stay repository variables: they are not secret, and the
build job, which does not reference the environment, has to read the
public key.

| Name | Kind | Where | Needed for | What it is |
| --- | --- | --- | --- | --- |
| `TAURI_SIGNING_PRIVATE_KEY` | secret | environment `release` | publishing anything | Updater private key, as the Tauri CLI writes it |
| `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` | secret | environment `release` | if the key has a password | Its password |
| `SEGCAP_UPDATER_PUBKEY` | variable | repository | publishing anything | The matching public key; baked into every build |
| `WINDOWS_CERTIFICATE` | secret | environment `release` | code signing, option 1 | Code signing certificate with private key, PFX, base64 |
| `WINDOWS_CERTIFICATE_PASSWORD` | secret | environment `release` | code signing, option 1 | Password of the PFX |
| `WINDOWS_TIMESTAMP_URL` | variable | repository | optional | RFC 3161 timestamp server; default `http://timestamp.digicert.com` |
| `AZURE_TENANT_ID`, `AZURE_CLIENT_ID`, `AZURE_CLIENT_SECRET` | secrets | environment `release` | code signing, option 2 | App registration allowed to sign with Azure Trusted Signing |
| `AZURE_TRUSTED_SIGNING_ENDPOINT`, `AZURE_TRUSTED_SIGNING_ACCOUNT`, `AZURE_TRUSTED_SIGNING_PROFILE` | variables | repository | code signing, option 2 | Endpoint address, account name, certificate profile name |
| `STABLE_INITIAL_ROLLOUT` | variable | repository | optional | First stable rollout step in percent; default 10 |

### The release environment

Only the `sign` job names the environment, so only that job can read its
secrets. Set it up once, before adding the key (Settings, Environments,
New environment, name `release`):

1. Under **Deployment branches and tags** choose "Selected branches and
   tags" and add the branch `main` and the tag pattern `v*`. A workflow
   run on any other ref then cannot start the sign job at all, whatever
   its workflow file says. This is the point of the environment: a
   repository secret can be read by a workflow on any branch that someone
   with write access pushes, an environment secret only from the refs
   listed here.
2. Add the secrets from the table to this environment, and remove any of
   the same name from the repository's own secrets. (A repository secret
   of the same name still works, because jobs in an environment see both,
   but it is then readable from every branch again.)
3. Optional: required reviewers. Every run that signs then waits for an
   approval, canaries included, so this suits a repository where
   releases are rare.

What the restriction means for each kind of run: canaries run on `main`;
dev and stable tags match `v*`; manual runs are refused by the plan job
unless they are on `main`. The `canary` tag and the `channel-*` tags never
start a run.

If the environment does not exist when the sign job first runs, GitHub
creates it, empty and unrestricted. That is harmless (it holds nothing)
but do restrict it before adding secrets.

What happens when things are absent:

- **No public key variable** (a fork, or this repository before the key
  is added): the installer is built with updates switched off,
  smoke-tested and kept as the workflow artifact
  `segcap-installer-unsigned` for 14 days. The sign job is skipped, so the
  environment is not touched, and no release, no manifest and no
  attestation are made. The run is green with a notice that says so.
- **Public key variable set, private key not visible to the sign job**
  (not added yet, or added somewhere the job cannot read): the sign job
  warns and signs nothing, and nothing after it runs. The run is green.
  The unsigned artifact of such a run is built with updates on; it can
  only ever take updates signed with the matching private key.
- **A run on a ref the environment does not allow**: the sign job fails
  with GitHub's message that the ref is not allowed to deploy to
  `release`. Nothing is signed or published.
- **No code signing certificate**: everything is published, with the
  updater signature but without Authenticode. See SmartScreen below.

An unsigned update manifest is never published: the helper that writes
manifests refuses to write one without a signature.

### Creating the updater key

Do this once, on your own machine, not in CI and not in a shared shell.
The private key must never be committed.

```sh
cd app
npm ci
npx tauri signer generate -w ~/.tauri/segcap-updater.key
```

The command asks for a password (use one) and writes two files:
`~/.tauri/segcap-updater.key` (private) and
`~/.tauri/segcap-updater.key.pub` (public). Then:

```sh
gh secret set TAURI_SIGNING_PRIVATE_KEY --env release --repo roshanasingh4/segcap < ~/.tauri/segcap-updater.key
gh secret set TAURI_SIGNING_PRIVATE_KEY_PASSWORD --env release --repo roshanasingh4/segcap    # asks for the value
gh variable set SEGCAP_UPDATER_PUBKEY --repo roshanasingh4/segcap < ~/.tauri/segcap-updater.key.pub
```

Create and restrict the environment first, see
[The release environment](#the-release-environment).

Keep a copy of the private key and its password somewhere safe and
offline (a password manager, a hardware-encrypted drive).

- **If the key is lost**, no existing install can ever be updated again:
  every user has to download and run a new installer by hand.
- **If the key leaks**, treat it as full compromise of the update channel
  for anyone who can also change a manifest. Rotate: generate a new pair,
  publish one more update signed with the old key that carries the new
  public key, then switch the secret. Installs that skip that bridging
  update need a manual install.

The first run after the key exists proves the pair: the verify job fails
at "Verify update signature with the baked key" if the public and private
keys do not belong together, and nothing is published.

## Verifying a download

Checksums:

```sh
gh release download v0.2.0 --repo roshanasingh4/segcap \
  --pattern '*-setup.exe' --pattern '*-setup.exe.sig' --pattern SHA256SUMS
sha256sum --check SHA256SUMS
```

On Windows without `sha256sum`:

```powershell
Get-FileHash .\segcap_0.2.0_x64-setup.exe -Algorithm SHA256
Get-Content .\SHA256SUMS
```

Build provenance: that this exact file was built by this repository's
release workflow, from which commit:

```sh
gh attestation verify segcap_0.2.0_x64-setup.exe \
  --repo roshanasingh4/segcap \
  --signer-workflow roshanasingh4/segcap/.github/workflows/release.yml
```

The checksum file protects against a damaged download, not against
someone who can replace release files: they could replace `SHA256SUMS`
too. The attestation and the updater signature are what an attacker
without the keys cannot produce.

The updater signature of an installer can be checked with the tool the
pipeline uses, given the public key:

```sh
cd app/src-tauri
SEGCAP_UPDATER_PUBKEY="$(cat ~/.tauri/segcap-updater.key.pub)" \
  cargo run --locked -p segcap-app-engine --bin segcap-verify-update -- \
  segcap_0.2.0_x64-setup.exe segcap_0.2.0_x64-setup.exe.sig 0.2.0
```

## SmartScreen and code signing

There are two unrelated signatures:

- The **updater signature** (minisign, the `.sig` file) is what the app
  checks before it installs an update. Windows knows nothing about it.
- The **Authenticode signature** is what Windows checks when a person
  starts the installer.

Without an Authenticode signature, Windows SmartScreen shows "Windows
protected your PC" when the downloaded installer is started, and the user
has to choose "More info", then "Run anyway". Browsers may also warn about
the download. Updates that the app installs itself are not affected in the
same way, because the file is not downloaded by a browser, but an unsigned
program stays unsigned. A certificate removes the "unknown publisher"
wording; SmartScreen reputation still builds with downloads over time for
standard certificates.

Two ways to sign, both optional and both skipped cleanly when their
secrets are absent. Both run in the sign job and nowhere else:

1. **A certificate file.** Set `WINDOWS_CERTIFICATE` to the base64 of a
   PFX (`base64 -w0 codesign.pfx | gh secret set WINDOWS_CERTIFICATE --env release`)
   and `WINDOWS_CERTIFICATE_PASSWORD`. The sign job imports it into its
   runner's certificate store, signs the installer with `signtool`
   (SHA-256, RFC 3161 timestamp) and removes the certificate again. Note
   that certificate authorities now issue code signing keys on hardware
   tokens or in cloud key stores, so a PFX is mostly an option for
   existing certificates.
2. **Azure Trusted Signing.** Set the three `AZURE_*` secrets and the
   three `AZURE_TRUSTED_SIGNING_*` variables. The sign job installs
   `trusted-signing-cli` at a pinned version and calls it for the
   installer.

Order matters and is fixed in the workflow: Authenticode first, because
it changes the file, then the updater signature over the final bytes.
Signing the installer again after the updater signature would invalidate
it; do not add such a step.

What is and is not signed. Only the **installer** carries the Authenticode
signature. The program inside it (`segcap-app.exe`) and the uninstaller
are packed into the installer by the build job, which has no certificate,
so once installed they are unsigned files. That is the price of keeping
the certificate out of the job that runs third-party code. It covers the
SmartScreen prompt on the downloaded installer; it does not give the
installed program a publisher name in Windows dialogs or in security
software. Signing the inner files as well would need a second isolated
step between compiling and bundling, and is not done today.

When code signing is configured, the sign job and the verify job both
fail unless the installer's Authenticode signature is valid.

## Trust model

What protects what, said plainly.

- **The bundle is signed; the manifest is not.** The installer carries a
  minisign signature made with the private key that only exists as a
  secret of the `release` environment (and in the owner's backup). The
  public key is baked into the program. The app installs nothing that
  does not verify against it. The manifest is plain JSON served over
  HTTPS from GitHub.
- **The signature covers the version.** The sign job writes the version
  into the signature's trusted comment, and the app requires it twice:
  the updater plugin through `requireSignedVersion` in tauri.conf.json,
  and the engine's own check of every downloaded bundle
  (`update::check_download`), which has no switch. A manifest therefore
  cannot present an old bundle under a new version number, and removing
  the setting from the configuration does not quietly change that.
- **The app refuses to go backwards or sideways.** It never installs a
  version that is not newer than itself, and never one whose version
  belongs to another channel. Together with the previous point: whatever a
  manifest says, the only thing it can make an install run is a bundle
  that was really signed for this channel and is really newer.
- **What someone who can change a manifest can still do.** That is anyone
  with write access to this repository's releases, GitHub itself, or
  someone who breaks TLS to github.com. They can withhold updates (halt,
  0 %, or an old manifest), and they can do the opposite: lift a halt,
  raise a rollout to 100 %, or point installs at any correctly signed,
  newer build of the channel, including one that was withdrawn. They
  cannot run code that was not signed with the key, cannot downgrade, and
  cannot move an install to another channel. The rollout fields are
  release management, not a security boundary.
- **What someone with the private key can do.** Sign anything. Combined
  with the ability to change a manifest, that is code execution on every
  install of that channel. The key is the root of trust. The pipeline
  keeps it away from third-party code by giving it to one job that
  installs a single pinned tool and runs nothing the build produced
  ([The sign job](#the-sign-job)), and away from other branches by
  keeping it in an environment restricted to `main` and `v*` tags.
- **What the build job can do.** It holds no key, but it decides the
  bytes that get signed. Code that runs there (a dependency's build
  script, an npm package) could alter the installer, and the sign job
  would sign the result. Lockfiles, the checks and the attestation limit
  and expose that; the isolation of the sign job does not prevent it.
- **Who can ship to which channel.** All three channels are signed by the
  same key. Who can merge to `main` can ship code to canary installs, and
  can start a manual dev run on `main`. A dev or stable release of any
  commit needs someone who can push a `v*` tag; protect those tags if that
  should be fewer people than can push branches. With the environment
  restricted as described, pushing a branch (and editing the workflow on
  it) is not enough to reach the key. Until the environment is restricted,
  it is: anyone with write access could run a changed workflow from a
  branch and read an unrestricted secret.
- **Attestations and Authenticode** are for people and for Windows. The
  app does not check them.
- **Rollout percentages are applied by the client.** An install that
  wants an update early can have it; the percentage limits exposure, it
  does not gate access. The installer is public anyway.
- **A halt is not instant and not a recall.** It reaches installs within
  a check interval and stops further installs; it does not undo any.

### A kill switch through the server, later

The server is not part of updates today, and this change does not touch
it. The device heartbeat (`POST /v1/heartbeat`, `docs/api.md`) already
carries `app_version` and answers `204` with no body. A later version
could answer with a small body instead, for example
`{"updates": {"halted": true, "min_version": "0.2.1"}}`, and the app could
treat it as one more reason to hold back: halted if either the manifest or
the server says so. That would give the operator of one server a switch
for their own fleet, reach devices within a heartbeat instead of a check
interval, and work even if GitHub is unreachable. It should stay
restrict-only: the server must never be able to name a bundle or a
signature, so that taking over a server never becomes a way to run code
on recorders.

## Not validated yet

The release workflow has not run on GitHub at the time of writing. The
helper scripts, the manifest logic, the publish, promote and rollout
steps (against a stand-in for the GitHub CLI), the build command (on
Linux) and the app's update decisions were exercised locally. The sign
job's central step was also run locally, with a throwaway key: the CLI
from `scripts/release/signer`, installed with `npm ci --ignore-scripts`,
signed a file with `tauri signer sign --app-version`, and
`segcap-verify-update` accepted the result for that version and refused
it for another version, for changed bytes and for a signature made
without `--app-version`. Still unproven until the first real run:

- the Windows build and the name of the produced installer;
- the hand-over between jobs: artifact names, the SHA-256 comparison, the
  sign job being skipped or warning when keys are absent, and the
  `release` environment with its branch and tag restriction;
- the Tauri CLI from the signer lockfile on a Windows runner;
- the smoke test's assumptions about the installer: the uninstall entry
  under `HKCU\...\Uninstall\segcap`, output of `--version` from a program
  without a console, and a clean folder after uninstall;
- both code signing options: finding `signtool` on the runner image and
  its timestamp options for the certificate, and everything about Trusted
  Signing;
- that checks called from `release.yml` report a failure on `main` the
  way [Checks on main](#checks-on-main) describes;
- attestation and release permissions as configured in the repository
  settings;
- an update end to end on Windows: download, signature check, the recheck
  before installing, passive install, restart, and the restart of the app
  when the installer cannot be started.

The first canary after the key is added is the test of all of these. Its
installer can be installed by hand; the second canary then shows whether
the first one updates itself.

## Program folder and data folder

The installer puts the program into `%LOCALAPPDATA%\segcap` (a per-user
install). Recordings go, by default, into `%LOCALAPPDATA%\segcap-data`,
a separate folder, so installing, updating and uninstalling never touch
them and the uninstaller leaves an empty program folder behind.

Versions before this separation used `%LOCALAPPDATA%\segcap` for both.
An install that already has a journal or a server binding marker there
keeps recording into it: nothing is moved and nothing is deleted. On such
a PC the program folder still holds recordings, the uninstaller removes
the program and leaves them alone, and the folder stays. A data folder
chosen in Settings is used as it is, wherever it is.

The smoke test starts the app with `APPDATA` and `LOCALAPPDATA` pointed at
a scratch folder. It fails if the app creates a `segcap` folder there,
the name that is reserved for the program under the real `LOCALAPPDATA`.
