#!/bin/sh
# Install axe: on Linux x86_64/aarch64 the latest release tarball, which CI
# packages per version, and everywhere else — or when that tarball does not
# run here — a build from source with cargo.
#   curl -fsSL https://raw.githubusercontent.com/qxphq/axe/main/install.sh | sh
# AXE_INSTALL_DIR overrides the destination; the default is ~/.local/bin.
# NixOS installs the flake instead: nix profile add --no-write-lock-file github:qxphq/axe#default.
set -eu

repo=qxphq/axe
base="https://github.com/$repo/releases/latest/download"
dir=${AXE_INSTALL_DIR:-"${HOME:-}/.local/bin"}

die() {
	printf 'install.sh: %s\n' "$*" >&2
	exit 1
}

# Put SRC at $dir/axe, beside the destination and renamed over it: a copy cut
# short (Ctrl-C, a full disk) must leave the previous binary as it was.
place() {
	mkdir -p "$dir" || die "cannot create $dir"
	cp "$1" "$dir/.axe.$$" && chmod 755 "$dir/.axe.$$" &&
		mv -f "$dir/.axe.$$" "$dir/axe" || {
		rm -f "$dir/.axe.$$"
		die "cannot install to $dir"
	}
	printf 'installed %s (%s)\n' "$dir/axe" "$2"
	case ":$PATH:" in
	*":$dir:"*) ;;
	*) printf 'add %s to PATH to run it as `axe`\n' "$dir" >&2 ;;
	esac
}

case ${HOME:-} in
'') [ -n "${AXE_INSTALL_DIR:-}" ] || die "HOME is not set; set AXE_INSTALL_DIR" ;;
esac

# NixOS: the package manager is the install that belongs there. The flake
# builds from source and wraps the tools axe shells out to, which a NixOS
# PATH does not otherwise promise.
if [ -e /etc/NIXOS ]; then
	command -v nix >/dev/null 2>&1 ||
		die "NixOS without nix; install with: nix profile add --no-write-lock-file github:$repo#default"
	nix profile add --no-write-lock-file "github:$repo#default" ||
		die "nix profile add failed"
	printf 'installed axe via nix from github:%s#default\n' "$repo"
	exit 0
fi

os=$(uname -s)
arch=$(uname -m)
case $arch in
amd64) arch=x86_64 ;;
arm64) arch=aarch64 ;;
esac

tmp=$(mktemp -d) || die "mktemp failed"
trap 'rm -rf "$tmp"' EXIT
trap 'exit 1' INT TERM HUP

# A release tarball for this machine, or nothing: it is used only when it
# downloads, its checksum matches and the binary it holds runs here. Every
# other case leaves the source build to be the answer, so a platform CI does
# not package — or an offline machine — is no worse off than before.
tarball() {
	[ "$os" = Linux ] || return 1
	case $arch in
	x86_64 | aarch64) ;;
	*) return 1 ;;
	esac
	command -v curl >/dev/null 2>&1 || return 1
	if command -v sha256sum >/dev/null 2>&1; then
		sum="sha256sum -c"
	elif command -v shasum >/dev/null 2>&1; then
		sum="shasum -a 256 -c"
	else
		return 1
	fi
	command -v tar >/dev/null 2>&1 || return 1
	tarfile=axe-$arch-unknown-linux-musl.tar.gz
	curl -fsSL -o "$tmp/$tarfile" "$base/$tarfile" 2>/dev/null || return 1
	curl -fsSL -o "$tmp/$tarfile.sha256" "$base/$tarfile.sha256" 2>/dev/null || return 1
	(cd "$tmp" && $sum "$tarfile.sha256") >/dev/null 2>&1 || return 1
	tar -xzf "$tmp/$tarfile" -C "$tmp" axe 2>/dev/null || return 1
	chmod 755 "$tmp/axe"
	version=$("$tmp/axe" --version 2>/dev/null) || return 1
	place "$tmp/axe" "$version"
}

if tarball; then
	exit 0
fi

# Everywhere else axe is built here, from the repository's main branch.
# Cargo is the one requirement, and it is named before anything is downloaded.
if ! command -v cargo >/dev/null 2>&1; then
	die "no release tarball for $os/$arch, so axe is built from source here and cargo is not on PATH.
  install a Rust toolchain with rustup (https://rustup.rs):
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
  then open a new shell (or source ~/.cargo/env) and run this again"
fi
command -v git >/dev/null 2>&1 ||
	die "git is required to fetch the source; install it and run this again"

cargo install --git "https://github.com/$repo" --locked --root "$tmp/root" ||
	die "cargo install failed"

# The binary is the authority on whether it runs here, and it is asked before
# it replaces anything: a failure leaves an existing install as it was.
version=$("$tmp/root/bin/axe" --version) ||
	die "the built binary does not run on this system ($os/$arch)"

place "$tmp/root/bin/axe" "$version"
