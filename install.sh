#!/bin/sh
# room installer: fetch the verified prebuilt `room` binary, and `simgit`,
# its name before the rename, as an alias, from GitHub Releases.
#
#   curl -fsSL https://raw.githubusercontent.com/abendrothj/room/main/install.sh | sh
#
# Environment (each also read under its old SIMGIT_ name):
#   ROOM_VERSION        release to install, vX.Y.Z or X.Y.Z (default: latest)
#   ROOM_INSTALL_DIR    install directory (default: ~/.local/bin)
#   ROOM_REQUIRE_SIGNATURE  refuse to install without minisign to check
#                       the release signature (default: check it when
#                       minisign is installed, else the checksum only)
#
# No Rust toolchain and no jq required. Unsupported platforms are reported
# instead of silently falling back.

set -eu

REPO="abendrothj/room"
# The key every release's SHA256SUMS is signed with (room/minisign.pub).
PUBLIC_KEY='RWTT6Elk+LYVr8TQtSOys9pS3bchCSi2iMkZCe+CkHLywqsls/rQxiNB'
VERSION="${ROOM_VERSION:-${SIMGIT_VERSION:-}}"
INSTALL_DIR="${ROOM_INSTALL_DIR:-${SIMGIT_INSTALL_DIR:-$HOME/.local/bin}}"
REQUIRE_SIGNATURE="${ROOM_REQUIRE_SIGNATURE:-${SIMGIT_REQUIRE_SIGNATURE:-}}"

die() {
	printf 'room: %s\n' "$1" >&2
	exit 1
}

# A tag is vX.Y.Z; accept it with or without the v. Anything else would be
# pasted into a download URL.
if [ -n "$VERSION" ]; then
	number=${VERSION#v}
	patch=${number#*.*.}
	case "$number" in
	"" | *[!0-9.]* | .* | *. | *..* | "$patch") number= ;;
	esac
	case "$patch" in
	"" | *.*) number= ;;
	esac
	[ -n "$number" ] || die "ROOM_VERSION must look like v1.2.3, got: $VERSION"
	VERSION="v$number"
fi

os="$(uname -s)"
arch="$(uname -m)"

case "$os" in
Darwin)
	case "$arch" in
	arm64 | aarch64) target="aarch64-apple-darwin" ;;
	x86_64) target="x86_64-apple-darwin" ;;
	*) die "unsupported macOS architecture: $arch" ;;
	esac
	;;
Linux)
	case "$arch" in
	aarch64 | arm64) target="aarch64-unknown-linux-gnu" ;;
	x86_64) target="x86_64-unknown-linux-gnu" ;;
	*) die "unsupported Linux architecture: $arch" ;;
	esac
	;;
MINGW* | MSYS* | CYGWIN* | Windows_NT)
	die "Windows is not supported (NTFS lacks the reflink primitive room needs); run room under WSL on btrfs/xfs, or use plain git worktree"
	;;
*)
	die "unsupported operating system: $os"
	;;
esac

asset="room-${target}.tar.gz"
if [ -n "$VERSION" ]; then
	release_url="https://github.com/${REPO}/releases/download/${VERSION}"
else
	release_url="https://github.com/${REPO}/releases/latest/download"
fi
url="${release_url}/${asset}"
sums_url="${release_url}/SHA256SUMS"

if command -v curl >/dev/null 2>&1; then
	fetch() { curl --proto '=https' --tlsv1.2 -fsSL "$1" -o "$2"; }
elif command -v wget >/dev/null 2>&1; then
	fetch() { wget -qO "$2" "$1"; }
else
	die "need curl or wget to download $url"
fi

if ! command -v minisign >/dev/null 2>&1 && [ -n "$REQUIRE_SIGNATURE" ]; then
	die "ROOM_REQUIRE_SIGNATURE is set but minisign is not installed"
fi

tmp="$(mktemp -d)"
stage_room=
stage_alias=
cleanup() {
	rm -rf "$tmp"
	[ -z "$stage_room" ] || rm -f "$stage_room"
	[ -z "$stage_alias" ] || rm -f "$stage_alias"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

printf 'room: downloading %s\n' "$url"
fetch "$sums_url" "$tmp/SHA256SUMS" ||
	die "could not download checksum manifest: $sums_url"
# With minisign installed, the checksums count only once the release key's
# signature over them verifies.
if command -v minisign >/dev/null 2>&1; then
	fetch "$sums_url.minisig" "$tmp/SHA256SUMS.minisig" ||
		die "could not download the checksum signature: $sums_url.minisig"
	minisign -V -P "$PUBLIC_KEY" -m "$tmp/SHA256SUMS" >/dev/null 2>&1 ||
		die "SHA256SUMS does not match the release signature; refusing to install"
else
	printf 'room: minisign not found; verified the checksum only\n'
fi
fetch "$url" "$tmp/$asset" || die "download failed: $url"

expected=
while IFS= read -r line || [ -n "$line" ]; do
	case "$line" in
	*"  $asset")
		digest=${line%% *}
		[ "$line" = "$digest  $asset" ] ||
			die "malformed checksum record for $asset"
		[ -z "$expected" ] ||
			die "duplicate checksum records for $asset"
		[ "${#digest}" -eq 64 ] ||
			die "malformed checksum for $asset"
		case "$digest" in
	*[!0123456789abcdefABCDEF]*)
		die "malformed checksum for $asset"
		;;
		esac
		expected=$digest
		;;
	*"$asset"*)
		die "malformed checksum record for $asset"
		;;
	esac
done <"$tmp/SHA256SUMS"
[ -n "$expected" ] || die "SHA256SUMS has no record for $asset"

if [ "$os" = Darwin ]; then
	if command -v shasum >/dev/null 2>&1; then
		actual_output="$(shasum -a 256 "$tmp/$asset")" ||
			die "could not checksum $asset with shasum"
	elif command -v sha256sum >/dev/null 2>&1; then
		actual_output="$(sha256sum "$tmp/$asset")" ||
			die "could not checksum $asset with sha256sum"
	else
		die "need shasum or sha256sum to verify $asset"
	fi
else
	if command -v sha256sum >/dev/null 2>&1; then
		actual_output="$(sha256sum "$tmp/$asset")" ||
			die "could not checksum $asset with sha256sum"
	elif command -v shasum >/dev/null 2>&1; then
		actual_output="$(shasum -a 256 "$tmp/$asset")" ||
			die "could not checksum $asset with shasum"
	else
		die "need sha256sum or shasum to verify $asset"
	fi
fi
actual=${actual_output%% *}
[ "${#actual}" -eq 64 ] || die "checksum tool returned malformed output"
case "$actual" in
*[!0123456789abcdefABCDEF]*) die "checksum tool returned malformed output" ;;
esac
[ "$actual" = "$expected" ] || die "checksum mismatch for $asset"

tar xzf "$tmp/$asset" -C "$tmp" || die "could not extract $asset"

archive_dir="$tmp/room-${target}"
canonical="$archive_dir/room"
alias="$archive_dir/simgit"
[ -f "$canonical" ] ||
	die "release archive did not contain room-${target}/room"
[ -f "$alias" ] || die "release archive did not contain room-${target}/simgit"
cmp -s "$canonical" "$alias" ||
	die "release archive contained non-equivalent room and simgit binaries"

# Another program may be called `room` or `simgit`: replace one only when it is
# an earlier room or simgit, which every release since 0.3 marks with the
# string cleanup_token. The file is read, never run.
for name in room simgit; do
	dest="$INSTALL_DIR/$name"
	if [ -e "$dest" ] || [ -L "$dest" ]; then
		[ -f "$dest" ] ||
			die "$dest is not a regular file; move it away or set ROOM_INSTALL_DIR"
		LC_ALL=C grep -q -F cleanup_token "$dest" 2>/dev/null ||
			die "$dest is not room or simgit; move it away or set ROOM_INSTALL_DIR"
	fi
done

mkdir -p "$INSTALL_DIR" || die "could not create $INSTALL_DIR"
stage_room="$(mktemp "$INSTALL_DIR/.room.XXXXXX")" ||
	die "could not stage room in $INSTALL_DIR"
stage_alias="$(mktemp "$INSTALL_DIR/.simgit.XXXXXX")" ||
	die "could not stage simgit in $INSTALL_DIR"
cp "$canonical" "$stage_room" || die "could not stage room"
cp "$canonical" "$stage_alias" || die "could not stage simgit"
chmod 755 "$stage_room" "$stage_alias" || die "could not make binaries executable"

staged_version="$("$stage_room" --version 2>/dev/null)" ||
	die "downloaded room failed its version check"
case "$staged_version" in
room\ *) ;;
*) die "downloaded canonical binary reported an unexpected identity" ;;
esac
if [ -n "$VERSION" ] && [ "$staged_version" != "room ${VERSION#v}" ]; then
	die "downloaded room version $staged_version does not match requested $VERSION"
fi

# Stage in the destination directory, then rename each executable into place.
# Existing processes retain their open executable while the aliases are updated.
mv -f "$stage_alias" "$INSTALL_DIR/simgit" ||
	die "could not install simgit into $INSTALL_DIR"
stage_alias=
mv -f "$stage_room" "$INSTALL_DIR/room" ||
	die "could not install room into $INSTALL_DIR"
stage_room=

installed="$("$INSTALL_DIR/room" --version 2>/dev/null)" ||
	die "installed room failed its version check"
case "$installed" in
room\ *) ;;
*) die "installed canonical binary reported an unexpected identity" ;;
esac
printf 'room: installed %s to %s (with the simgit alias)\n' "$installed" "$INSTALL_DIR"

case ":${PATH:-}:" in
*":$INSTALL_DIR:"*) ;;
*)
	printf 'room: %s is not on PATH; add it with:\n  export PATH="%s:$PATH"\n' \
		"$INSTALL_DIR" "$INSTALL_DIR"
	;;
esac

# The hint matters only where clones are not copy-on-write, so ask room's own
# probe about the install filesystem, which is usually the one holding $HOME.
if [ "$os" = Linux ] && ! command -v fuse-overlayfs >/dev/null 2>&1; then
	case "$(cd "$INSTALL_DIR" && "$INSTALL_DIR/room" --json doctor 2>/dev/null)" in
	*'"cow_supported": true'*) ;;
	*)
		printf 'room: fuse-overlayfs not found — on a non-reflink filesystem (ext4) room falls back to a plain checkout.\n         Install it (e.g. apt-get install fuse-overlayfs) to keep the copy-on-write path.\n'
		;;
	esac
fi
