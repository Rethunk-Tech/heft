#!/usr/bin/env bash
# Publish a heft release to the AUR from this machine. `rgit release vX.Y.Z`
# runs it as its release hook (.rgit.toml) once the tag is pushed, with
# RGIT_RELEASE_VERSION and RGIT_RELEASE_TAG set, and lands the commits it makes.
#
# Points `heft` at the tag, publishes it, waits for the release run, fills
# `heft-bin` from the published sums and publishes that. A rerun of the same
# `rgit release` resumes here: every step is a no-op once done.
#
# The `heft` checksum cannot live in the tagged commit: makepkg checksums a git
# source over the tagged tree, and the PKGBUILD is part of that tree. So the
# sum is a commit on top of the tag. It is taken from the local tag, which gives
# the same sum as a GitHub clone.
#
# The AUR account is shared with packages that are not ours, so the AUR push
# names its two package bases and never iterates over the account's repos.
set -euo pipefail

version=${RGIT_RELEASE_VERSION:-}
tag=${RGIT_RELEASE_TAG:-}
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ && $tag == "v$version" ]] || {
  echo "${0##*/}: run by rgit release (RGIT_RELEASE_VERSION, RGIT_RELEASE_TAG unset or malformed)" >&2
  exit 2
}
repo=Rethunk-Tech/heft
root=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
aur="$root/packaging/aur"
cd "$root"

die() {
  echo "${0##*/}: $*" >&2
  exit 1
}

# A sum that did not arrive as 64 hex characters is an error page or a
# truncated read, and writing it into a PKGBUILD hides that until a user builds.
hex64() {
  [[ $1 =~ ^[0-9a-f]{64}$ ]] || die "not a sha256: $1"
  printf '%s\n' "$1"
}

# makepkg is Arch-only. The package directory is copied in rather than mounted
# writable, so nothing in the tree ends up owned by the container's user.
in_arch() {
  local pkg=$1 script=$2
  docker run --rm -i -v "$root:/repo:ro" archlinux:base-devel bash -c '
    set -e
    pacman -Sy --noconfirm --needed --quiet git >/dev/null 2>&1
    useradd -m b
    git config --system --add safe.directory "*"
    cp -r "/repo/packaging/aur/$1" /tmp/p
    chown -R b /tmp/p
    cd /tmp/p
    su b -c "$2"
  ' _ "$pkg" "$script"
}

srcinfo() { in_arch "$1" 'makepkg --printsrcinfo' >"$aur/$1/.SRCINFO"; }

set_sum() { sed -i "s|^$1=('[^']*')|$1=('$2')|" "$3"; }

set_pkgver() { sed -i "s/^pkgver=.*/pkgver=$version/; s/^pkgrel=.*/pkgrel=1/" "$aur/$1/PKGBUILD"; }

aur_push() {
  local pkg=$1 work
  work=$(mktemp -d)
  git clone -q "ssh://aur@aur.archlinux.org/$pkg.git" "$work/$pkg"
  cp "$aur/LICENSE" "$aur/$pkg/PKGBUILD" "$aur/$pkg/.SRCINFO" "$work/$pkg/"
  git -C "$work/$pkg" add PKGBUILD .SRCINFO LICENSE
  if git -C "$work/$pkg" diff --cached --quiet; then
    echo "AUR $pkg already at $version"
  else
    git -C "$work/$pkg" commit -q -m "heft $version"
    # The AUR accepts pushes to master only.
    git -C "$work/$pkg" push -q origin master
    echo "AUR $pkg pushed $version"
  fi
  rm -rf -- "$work"
}

point_heft() {
  set_pkgver heft
  # A later source= wins, so the sum comes from the local tag.
  local sum
  sum=$(in_arch heft "echo 'source=(\"heft::git+file:///repo#tag=$tag\")' >>PKGBUILD && makepkg -g" |
    sed -n "s/^sha256sums=('\([^']*\)')$/\1/p")
  set_sum sha256sums "$(hex64 "$sum")" "$aur/heft/PKGBUILD"
  srcinfo heft
  git add "$aur/heft"
  git diff --cached --quiet || git commit -q -m "chore(aur): heft $version"
}

publish() {
  git rev-parse -q --verify "refs/tags/$tag" >/dev/null || die "no tag $tag"
  point_heft
  aur_push heft

  local sha run=""
  sha=$(git rev-parse "$tag^{commit}")
  for _ in $(seq 30); do
    run=$(gh run list -R "$repo" --workflow release.yml --commit "$sha" --limit 1 --json databaseId --jq '.[0].databaseId // empty')
    [[ -n $run ]] && break
    sleep 10
  done
  [[ -n $run ]] || die "no release run for $sha after 5 minutes"
  gh run watch -R "$repo" "$run" --exit-status >/dev/null || die "release run $run failed"

  # The binary sums come from the .sha256 files the release publishes rather
  # than from `makepkg -g`, which hashes only the running architecture's
  # sources and would leave the aarch64 array stale and looking correct.
  local rel="https://github.com/$repo/releases/download/$tag"
  published() { hex64 "$(curl -fsSL "$rel/$1.sha256" | cut -d' ' -f1)"; }
  set_pkgver heft-bin
  local s
  s=$(published heft-completions-man.tar.gz) || exit
  set_sum sha256sums "$s" "$aur/heft-bin/PKGBUILD"
  s=$(published heft-x86_64-unknown-linux-musl) || exit
  set_sum sha256sums_x86_64 "$s" "$aur/heft-bin/PKGBUILD"
  s=$(published heft-aarch64-unknown-linux-musl) || exit
  set_sum sha256sums_aarch64 "$s" "$aur/heft-bin/PKGBUILD"
  srcinfo heft-bin
  git add "$aur/heft-bin"
  git diff --cached --quiet || git commit -q -m "chore(aur): heft-bin $version"
  aur_push heft-bin
}

publish
