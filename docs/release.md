# Releasing the Windows app

How the recorder (`app/`) is built, signed, published, rolled out, halted
and verified. The workflows are `.github/workflows/release.yml` and
`.github/workflows/rollout.yml`; the helpers they call are in
`scripts/release/`; the app side is `app/src-tauri/engine/src/update.rs`
(decisions, tested) and `app/src-tauri/src/updater.rs` (glue).

Until the secrets under [Secrets and variables](#secrets-and-variables)
exist, every run still builds and smoke-tests an installer and keeps it as
a workflow artifact, but publishes nothing.

## Channels

| Channel | Built from | Version | Files | Who gets it |
| --- | --- | --- | --- | --- |
| canary | every push to `main`, after the checks pass | `X.Y.Z-canary.N` | rolling pre-release `canary` | every canary install |
| dev | tags `vX.Y.Z-dev.N`, or a manual run with channel `dev` | `X.Y.Z-dev.N` | pre-release `vX.Y.Z-dev.N` | every dev install |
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
plan -> checks -> build -> smoke -> attest -> publish
                                              promote   (stable only, when the draft is published)
```

- **plan** decides channel, version and release tag, and first runs the
  helper's own tests (`scripts/release/test_release.py`).
- **checks** is `ci.yml`, called as a reusable workflow. A release is
  gated on the checks of exactly the commit it is built from, in the same
  run, for pushes, tags and manual runs alike. The alternative, starting
  from `workflow_run` when the separate CI run finishes, cannot gate tags
  (no CI run exists for a tag), runs with the workflow file of the default
  branch instead of the commit being released, and needs careful filtering
  because pull request runs from forks also raise it. The price of the
  chosen design is that a push to `main` runs the checks twice, once in
  `ci` and once in `release`.
- **build** (Windows) compiles with `tauri build --no-bundle`, then
  bundles and signs with `tauri bundle`. The signing keys exist only in
  the bundle step, so npm packages and cargo build scripts never see them.
  It then verifies the update signature with the public key it baked into
  the program (`segcap-verify-update`): a key pair that does not match
  would ship a program that can never update again.
- **smoke** (a second, clean Windows machine) runs
  `scripts/release/smoke.py`: silent install, version in the uninstall
  entry and in the program's version resource, `segcap-app --version`,
  start the program and require it to still be running after ten seconds,
  silent uninstall, nothing left behind. Nothing is attested or published
  if it fails.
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
releases, only `attest` can mint attestations, `build` and `smoke` can
only read the repository. There is no `pull_request_target` trigger, and
text that people write (tag names, workflow inputs, release notes) reaches
scripts only through environment variables.

## Cutting a release

### Canary

Merge to `main`. Nothing else. The rolling `canary` pre-release always
holds the newest build and the one before it.

A canary can also be rebuilt by hand: Actions, release, Run workflow, on
`main`, channel `canary`.

### Dev

Either tag a commit whose base version matches:

```sh
git tag v0.2.0-dev.1 <commit>
git push origin v0.2.0-dev.1
```

or run the workflow by hand on any branch with channel `dev`; it then
numbers the build itself and creates the tag `v<base>-dev.<run number>`.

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

| Name | Kind | Needed for | What it is |
| --- | --- | --- | --- |
| `TAURI_SIGNING_PRIVATE_KEY` | secret | publishing anything | Updater private key, as the Tauri CLI writes it |
| `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` | secret | if the key has a password | Its password |
| `SEGCAP_UPDATER_PUBKEY` | variable | publishing anything | The matching public key; baked into every build |
| `WINDOWS_CERTIFICATE` | secret | code signing, option 1 | Code signing certificate with private key, PFX, base64 |
| `WINDOWS_CERTIFICATE_PASSWORD` | secret | code signing, option 1 | Password of the PFX |
| `WINDOWS_TIMESTAMP_URL` | variable | optional | Timestamp server; default `http://timestamp.digicert.com` |
| `AZURE_TENANT_ID`, `AZURE_CLIENT_ID`, `AZURE_CLIENT_SECRET` | secrets | code signing, option 2 | App registration allowed to sign with Azure Trusted Signing |
| `AZURE_TRUSTED_SIGNING_ENDPOINT`, `AZURE_TRUSTED_SIGNING_ACCOUNT`, `AZURE_TRUSTED_SIGNING_PROFILE` | variables | code signing, option 2 | Endpoint address, account name, certificate profile name |
| `STABLE_INITIAL_ROLLOUT` | variable | optional | First stable rollout step in percent; default 10 |

What happens when they are absent:

- **No updater key, or no public key variable** (a fork, or this
  repository before the key is added): the installer is built with updates
  switched off, smoke-tested and kept as the workflow artifact
  `segcap-installer` for 14 days. No release, no manifest and no
  attestation are made, and the run is green with a notice that says so.
  An unsigned update manifest is never published: the helper that writes
  manifests refuses to write one without a signature.
- **No code signing certificate**: everything is published, with the
  updater signature but without Authenticode. See SmartScreen below.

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
gh secret set TAURI_SIGNING_PRIVATE_KEY --repo roshanasingh4/segcap < ~/.tauri/segcap-updater.key
gh secret set TAURI_SIGNING_PRIVATE_KEY_PASSWORD --repo roshanasingh4/segcap    # asks for the value
gh variable set SEGCAP_UPDATER_PUBKEY --repo roshanasingh4/segcap < ~/.tauri/segcap-updater.key.pub
```

Keep a copy of the private key and its password somewhere safe and
offline (a password manager, a hardware-encrypted drive).

- **If the key is lost**, no existing install can ever be updated again:
  every user has to download and run a new installer by hand.
- **If the key leaks**, treat it as full compromise of the update channel
  for anyone who can also change a manifest. Rotate: generate a new pair,
  publish one more update signed with the old key that carries the new
  public key, then switch the secret. Installs that skip that bridging
  update need a manual install.

The first build after the secrets exist proves the pair: the build fails
at "Verify update signature with the baked key" if the public and private
keys do not belong together.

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
secrets are absent:

1. **A certificate file.** Set `WINDOWS_CERTIFICATE` to the base64 of a
   PFX (`base64 -w0 codesign.pfx | gh secret set WINDOWS_CERTIFICATE`) and
   `WINDOWS_CERTIFICATE_PASSWORD`. The build imports it into the runner's
   certificate store for the bundle step only and removes it afterwards.
   Note that certificate authorities now issue code signing keys on
   hardware tokens or in cloud key stores, so a PFX is mostly an option
   for existing certificates.
2. **Azure Trusted Signing.** Set the three `AZURE_*` secrets and the
   three `AZURE_TRUSTED_SIGNING_*` variables. The build installs
   `trusted-signing-cli` and Tauri calls it for every file.

Either way Tauri signs the program, the uninstaller and the installer
during bundling and only then writes the updater signature over the
finished installer. Signing the installer in a later step would change the
file and invalidate the updater signature; do not add such a step.

When code signing is configured the build fails unless the installer's
Authenticode signature is valid.

## Trust model

What protects what, said plainly.

- **The bundle is signed; the manifest is not.** The installer carries a
  minisign signature made with the private key that only exists as a
  repository secret (and in the owner's backup). The public key is baked
  into the program. The app installs nothing that does not verify against
  it. The manifest is plain JSON served over HTTPS from GitHub.
- **The signature covers the version.** The Tauri CLI writes the version
  into the signature's trusted comment, and the app is configured to
  require it (`requireSignedVersion`). A manifest therefore cannot present
  an old bundle under a new version number.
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
  install of that channel. The key is the root of trust; the build keeps
  it away from third-party code by only exposing it to the bundle step.
- **Canary builds are signed by the same key** and built from every merge
  to `main`. Who can merge to `main` can ship code to canary installs.
  Dev and stable need someone who can push a tag.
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
steps (against a stand-in for the GitHub CLI), the compile and bundle
commands (on Linux, without signing) and the app's update decisions were
exercised locally. Still unproven until the first real run:

- the Windows build with updater signing and the name of the produced
  installer;
- the smoke test's assumptions about the installer: the uninstall entry
  under `HKCU\...\Uninstall\segcap`, output of `--version` from a program
  without a console, and a clean folder after uninstall;
- both code signing options, the Trusted Signing one in particular;
- attestation and release permissions as configured in the repository
  settings;
- an update end to end on Windows: download, signature check, passive
  install, restart.

The first canary after the key is added is the test of all of these. Its
installer can be installed by hand; the second canary then shows whether
the first one updates itself.

One existing detail to keep in mind when testing uninstall: the default
data folder (`%LOCALAPPDATA%\segcap`) is also where the installer puts the
program for a per-user install. The uninstaller removes the program and
leaves recordings alone, so the folder stays when it holds data.
