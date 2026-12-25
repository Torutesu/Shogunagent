#!/bin/sh
# Install the `shogun` and `shogun-api` commands from a GitHub release, after checking the
# archive's SHA-256. Nothing runs in the background and no other file is changed.
#
#   curl -fsSL https://raw.githubusercontent.com/Torutesu/Shogunagent/main/install.sh | sh
#
# SHOGUN_VERSION       a tag such as v0.3.0 (default: the latest release)
# SHOGUN_INSTALL_DIR   where the commands go (default: ~/.local/bin)
set -eu

main() {
  releases="${SHOGUN_RELEASES_URL:-https://github.com/Torutesu/Shogunagent/releases}"
  dir="${SHOGUN_INSTALL_DIR:-$HOME/.local/bin}"

  case "$(uname -s)" in
    Linux) system=unknown-linux-gnu ;;
    Darwin) system=apple-darwin ;;
    *) fail "there is no build for $(uname -s). On Windows, use WSL." ;;
  esac
  case "$(uname -m)" in
    x86_64 | amd64) machine=x86_64 ;;
    arm64 | aarch64) machine=aarch64 ;;
    *) fail "there is no build for $(uname -m)." ;;
  esac
  target="$machine-$system"
  command -v curl >/dev/null || fail "curl is needed."

  tag="${SHOGUN_VERSION:-}"
  if [ -z "$tag" ]; then
    # The latest-release page redirects to its tag; no API, no rate limit.
    tag="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "$releases/latest")" || fail "cannot reach $releases"
    tag="${tag##*/}"
  fi
  case "$tag" in
    v[0-9]*) ;;
    *) fail "no release found at $releases" ;;
  esac
  case "$tag" in *[!A-Za-z0-9.-]*) fail "unexpected release name" ;; esac

  name="shogunagent-$tag-$target"
  work="$(mktemp -d)"
  trap 'rm -rf "$work"' EXIT
  echo "Downloading $name"
  curl -fsSL -o "$work/$name.tar.gz" "$releases/download/$tag/$name.tar.gz" ||
    fail "$tag has no build for $target. Build from source: https://github.com/Torutesu/Shogunagent#build-from-source"
  curl -fsSL -o "$work/$name.tar.gz.sha256" "$releases/download/$tag/$name.tar.gz.sha256" || fail "$tag has no checksum for $target"
  want="$(cut -d ' ' -f 1 "$work/$name.tar.gz.sha256")"
  if command -v sha256sum >/dev/null; then
    got="$(sha256sum "$work/$name.tar.gz" | cut -d ' ' -f 1)"
  else
    got="$(shasum -a 256 "$work/$name.tar.gz" | cut -d ' ' -f 1)"
  fi
  [ -n "$want" ] && [ "$want" = "$got" ] || fail "the download does not match its checksum. Nothing was installed."

  tar -xzf "$work/$name.tar.gz" -C "$work" "$name/shogun" "$name/shogun-api"
  "$work/$name/shogun" help 2>/dev/null | grep -q '^    demo ' ||
    fail "$tag does not start on this system, or is older than this installer. Nothing was installed."
  mkdir -p "$dir"
  for command in shogun-api shogun; do
    # Moved into place, so a running copy is never written over.
    cp "$work/$name/$command" "$dir/.$command.new"
    chmod 755 "$dir/.$command.new"
    mv -f "$dir/.$command.new" "$dir/$command"
  done
  echo "Installed shogun $tag in $dir"
  case ":$PATH:" in
    *":$dir:"*) echo "Try it: shogun demo" ;;
    *)
      echo "Try it: $dir/shogun demo"
      case "${SHELL:-}" in
        */zsh) rc="~/.zshrc" ;;
        */bash) if [ "$system" = apple-darwin ]; then rc="~/.bash_profile"; else rc="~/.bashrc"; fi ;;
        *) rc="" ;;
      esac
      if [ -n "$rc" ]; then
        echo "To type just 'shogun', run this and open a new terminal:"
        echo "  echo 'export PATH=\"$dir:\$PATH\"' >> $rc"
      else
        echo "To type just 'shogun', add $dir to your PATH."
      fi
      ;;
  esac
}

fail() {
  echo "install: $1" >&2
  exit 1
}

# Called last, so a download cut short runs nothing.
main
