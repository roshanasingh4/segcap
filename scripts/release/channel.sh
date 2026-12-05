# Shell functions for reading and writing a channel manifest. Sourced by
# the release and rollout workflows; needs GH_TOKEN, GH_REPO and GITHUB_SHA.
#
# A channel manifest is the asset latest.json of the rolling release
# channel-<name>, so its address never changes:
#   https://github.com/<owner>/<repo>/releases/download/channel-<name>/latest.json

# channel_fetch <channel> <file>
# Downloads the manifest the channel serves now. Leaves no file when the
# channel has no release or no manifest yet; fails on any other error.
channel_fetch() {
  local tag="channel-$1" out="$2" id
  rm -f "$out"
  if ! gh api "repos/$GH_REPO/releases/tags/$tag" \
      --jq '.assets[] | select(.name == "latest.json") | .id' > "$out.id" 2> "$out.err"; then
    if grep -q 'HTTP 404' "$out.err"; then
      rm -f "$out.id" "$out.err"
      return 0
    fi
    cat "$out.err" >&2
    return 1
  fi
  id="$(head -n 1 "$out.id")"
  rm -f "$out.id" "$out.err"
  if [ -z "$id" ]; then
    return 0
  fi
  gh api -H 'Accept: application/octet-stream' "repos/$GH_REPO/releases/assets/$id" > "$out"
}

# channel_publish <channel> <file>
# Makes <file> the channel's manifest, creating the channel's release the
# first time. Replacing an asset is delete then upload, so for a moment
# the address answers 404; the app treats that as a failed check and asks
# again later.
channel_publish() {
  local channel="$1" file="$2" tag="channel-$1" staging
  if ! gh release view "$tag" > /dev/null 2>&1; then
    gh release create "$tag" --prerelease --target "$GITHUB_SHA" \
      --title "Update channel: $channel" \
      --notes "Holds latest.json, the update manifest that $channel builds of segcap read. It is rewritten by the release and rollout workflows; see docs/release.md. Installers are in the other releases."
  fi
  staging="$(mktemp -d)"
  cp "$file" "$staging/latest.json"
  gh release upload "$tag" "$staging/latest.json" --clobber
  rm -rf "$staging"
}
