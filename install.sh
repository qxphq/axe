#!/bin/sh
# Install axe, always from source: on NixOS the flake, anywhere else cargo,
# which needs a Rust toolchain on the machine.
#   curl -fsSL https://raw.githubusercontent.com/qxphq/axe/main/install.sh | sh
# AXE_INSTALL_DIR overrides the destination; the default is ~/.local/bin.
set -eu

repo=qxphq/axe
dir=${AXE_INSTALL_DIR:-"${HOME:-}/.local/bin"}

die() {
	printf 'install.sh: %s\n' "$*" >&2
	exit 1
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

# Everywhere else axe is built here, from the repository's main branch.
# Cargo is the one requirement, and it is named before anything is downloaded.
if ! command -v cargo >/dev/null 2>&1; then
	die "axe is built from source here and cargo is not on PATH.
  install a Rust toolchain with rustup (https://rustup.rs):
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
  then open a new shell (or source ~/.cargo/env) and run this again"
fi
command -v git >/dev/null 2>&1 ||
	die "git is required to fetch the source; install it and run this again"

tmp=$(mktemp -d) || die "mktemp failed"
trap 'rm -rf "$tmp"' EXIT
trap 'exit 1' INT TERM HUP

cargo install --git "https://github.com/$repo" --locked --root "$tmp/root" ||
	die "cargo install failed"

# The binary is the authority on whether it runs here, and it is asked before
# it replaces anything: a failure leaves an existing install as it was.
version=$("$tmp/root/bin/axe" --version) ||
	die "the built binary does not run on this system ($(uname -s)/$(uname -m))"

mkdir -p "$dir" || die "cannot create $dir"
# Beside the destination and renamed over it: a copy cut short (Ctrl-C, a full
# disk) must leave the previous binary as it was.
cp "$tmp/root/bin/axe" "$dir/.axe.$$" && chmod 755 "$dir/.axe.$$" &&
	mv -f "$dir/.axe.$$" "$dir/axe" || {
	rm -f "$dir/.axe.$$"
	die "cannot install to $dir"
}
printf 'installed %s (%s)\n' "$dir/axe" "$version"

case ":$PATH:" in
*":$dir:"*) ;;
*) printf 'add %s to PATH to run it as `axe`\n' "$dir" >&2 ;;
esac
