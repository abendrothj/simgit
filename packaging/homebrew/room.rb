# Homebrew formula for `room` and its `simgit` alias.
#
# Installs the prebuilt binaries attached to the GitHub release, so no Rust
# toolchain is pulled in. Update `version` and the four `sha256` values for
# each tagged release; the digests are published as the release's SHA256SUMS.
#
#   brew install abendrothj/tap/room
class Room < Formula
  desc "Cheap, isolated copy-on-write Git worktrees for running many agents at once"
  homepage "https://github.com/abendrothj/room"
  version "0.6.0"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/abendrothj/room/releases/download/v0.6.0/room-aarch64-apple-darwin.tar.gz"
      sha256 "6a49134d37a1c28277b1584df9725990ac82d2ea7909df2c43d6e54de670857d"
    end
    on_intel do
      url "https://github.com/abendrothj/room/releases/download/v0.6.0/room-x86_64-apple-darwin.tar.gz"
      sha256 "7358ed1428377350cdb1f73fa27c144e1ac7f1c8749d1681c99f6d200ae6dcb5"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/abendrothj/room/releases/download/v0.6.0/room-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "8cd414d27a7d3bf4be767abc5e08baca512a9c6e43f5e4a8dcc01da26bb27558"
    end
    on_intel do
      url "https://github.com/abendrothj/room/releases/download/v0.6.0/room-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "e284d5301daf8f3ec047040222abda9063e7289e299b9c61d2e9c7a762bf5a59"
    end
  end

  def install
    # Release archives ship both names; `simgit` is the same program, so
    # install `room` and link the alias to it.
    bin.install "room"
    bin.install_symlink bin/"room" => "simgit"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/room --version")
  end
end
