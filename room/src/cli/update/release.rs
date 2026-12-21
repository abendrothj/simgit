//! What a release is and how to trust one: its version, its checksum
//! manifest, and the signature over that manifest. Network access goes
//! through `curl`, as `install.sh` does.

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::fmt;
use std::process::{Command, Stdio};

pub(crate) const RELEASES_URL: &str = "https://github.com/abendrothj/room/releases";

/// The key `release.yml` signs every `SHA256SUMS` with. Changing it strands
/// every install that trusts only this one; see CONTRIBUTING.md, "Releasing".
pub(crate) const RELEASE_PUBLIC_KEY: &str = include_str!("../../../minisign.pub");

/// Read only by debug builds, so tests can sign their own releases; a
/// shipped binary trusts nothing but `RELEASE_PUBLIC_KEY`.
const TEST_PUBLIC_KEY_VARIABLE: &str = "ROOM_UPDATE_PUBLIC_KEY";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Version {
    major: u64,
    minor: u64,
    patch: u64,
}

impl Version {
    /// `X.Y.Z` or `vX.Y.Z` and nothing else: a pre-release or build suffix is
    /// not a release `update` moves to.
    pub(crate) fn parse(text: &str) -> Option<Version> {
        let text = text.strip_prefix('v').unwrap_or(text);
        let mut parts = text.split('.').map(|part| {
            if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            part.parse::<u64>().ok()
        });
        let version = Version {
            major: parts.next()??,
            minor: parts.next()??,
            patch: parts.next()??,
        };
        parts.next().is_none().then_some(version)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

pub(crate) fn current_version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).expect("the crate version is X.Y.Z")
}

/// The release a `releases/latest` redirect names, if it names one of this
/// repository's.
pub(crate) fn tag_from_redirect(url: &str) -> Option<Version> {
    let tag = url
        .trim()
        .strip_prefix(RELEASES_URL)?
        .strip_prefix("/tag/v")?;
    Version::parse(tag)
}

/// The release archive for the platform this binary was built for.
pub(crate) fn asset_name() -> Result<&'static str> {
    Ok(match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "room-aarch64-apple-darwin.tar.gz",
        ("macos", "x86_64") => "room-x86_64-apple-darwin.tar.gz",
        ("linux", "aarch64") => "room-aarch64-unknown-linux-gnu.tar.gz",
        ("linux", "x86_64") => "room-x86_64-unknown-linux-gnu.tar.gz",
        (os, arch) => bail!("no room release is built for {arch} {os}"),
    })
}

/// The digest `manifest` records for `asset`, held to the same rules as
/// `install.sh`: exactly one `<64 hex digits>  <asset>` line.
pub(crate) fn checksum_for(manifest: &str, asset: &str) -> Result<String> {
    let mut found = None;
    for line in manifest.lines() {
        if !line.contains(asset) {
            continue;
        }
        let digest = line
            .strip_suffix(asset)
            .and_then(|rest| rest.strip_suffix("  "))
            .filter(|digest| digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()));
        let Some(digest) = digest else {
            bail!("malformed checksum record for {asset}");
        };
        if found.is_some() {
            bail!("duplicate checksum records for {asset}");
        }
        found = Some(digest.to_ascii_lowercase());
    }
    found.with_context(|| format!("SHA256SUMS has no record for {asset}"))
}

/// Check `signature` (a `.minisig` file's text) over `manifest` with
/// `public_key` (a `.pub` file's text).
pub(crate) fn verify_manifest(manifest: &[u8], signature: &str, public_key: &str) -> Result<()> {
    let key = minisign_verify::PublicKey::decode(public_key)
        .map_err(|error| anyhow::anyhow!("unreadable release public key: {error}"))?;
    let signature = minisign_verify::Signature::decode(signature)
        .map_err(|error| anyhow::anyhow!("unreadable release signature: {error}"))?;
    key.verify(manifest, &signature, false)
        .map_err(|error| anyhow::anyhow!("the release signature does not verify: {error}"))
}

/// The key releases are checked against.
pub(crate) fn public_key() -> String {
    test_public_key().unwrap_or_else(|| RELEASE_PUBLIC_KEY.to_owned())
}

/// Whether this binary is one `release.yml` built, the only kind `update`
/// may replace with a release.
pub(crate) fn release_build() -> bool {
    option_env!("ROOM_RELEASE_BUILD").is_some() || test_public_key().is_some()
}

fn test_public_key() -> Option<String> {
    if !cfg!(debug_assertions) {
        return None;
    }
    std::env::var(TEST_PUBLIC_KEY_VARIABLE).ok()
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// `curl` restricted to HTTPS with TLS 1.2 or later, failing on HTTP errors,
/// and giving up on a server it cannot reach. `-q`, which curl honours only
/// as the first argument, keeps a user's `.curlrc` out: `location` there would
/// follow the `releases/latest` redirect and lose its answer.
pub(crate) fn curl() -> Command {
    let mut command = Command::new("curl");
    command.args([
        "-q",
        "--proto",
        "=https",
        "--tlsv1.2",
        "--connect-timeout",
        "10",
        "-fsS",
    ]);
    command
}

/// Where an install learns of new releases: the place its own upgrade command
/// installs from, so it never hears of one that command cannot install yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Feed {
    /// GitHub's `releases/latest` redirect, which `room update` installs from.
    GitHub,
    /// The tap's formula, which `brew upgrade room` installs from.
    Homebrew,
    /// crates.io's index, which `cargo install roomtree` installs from.
    Crates,
}

impl Feed {
    pub(crate) fn url(self) -> String {
        match self {
            Feed::GitHub => format!("{RELEASES_URL}/latest"),
            Feed::Homebrew => {
                "https://raw.githubusercontent.com/abendrothj/homebrew-tap/main/Formula/room.rb"
                    .to_owned()
            }
            Feed::Crates => "https://index.crates.io/ro/om/roomtree".to_owned(),
        }
    }

    /// The `curl` arguments that put the feed's answer on stdout: GitHub's
    /// answer is the redirect itself, the others are the response body.
    pub(crate) fn answer_args(self) -> &'static [&'static str] {
        match self {
            Feed::GitHub => &["-o", "/dev/null", "-w", "%{redirect_url}"],
            Feed::Homebrew | Feed::Crates => &[],
        }
    }

    /// The notice's cache file for this feed, in room's cache directory.
    pub(crate) fn cache_name(self) -> &'static str {
        match self {
            Feed::GitHub => "latest",
            Feed::Homebrew => "latest-homebrew",
            Feed::Crates => "latest-crates",
        }
    }

    /// The release an answer names. A partial or foreign answer names none,
    /// and neither does a pre-release or a yanked crate.
    pub(crate) fn parse(self, answer: &str) -> Option<Version> {
        match self {
            Feed::GitHub => tag_from_redirect(answer),
            Feed::Homebrew => answer.lines().find_map(|line| {
                let quoted = line.trim().strip_prefix("version \"")?;
                Version::parse(quoted.strip_suffix('"')?)
            }),
            Feed::Crates => answer
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .filter(|entry| entry["yanked"] == false)
                .filter_map(|entry| Version::parse(entry["vers"].as_str()?))
                .max(),
        }
    }
}

/// The newest release `feed` offers.
pub(crate) fn latest_from(feed: Feed) -> Result<Version> {
    let output = curl()
        .args(["--max-time", "30"])
        .args(feed.answer_args())
        .arg(feed.url())
        .stdin(Stdio::null())
        .output();
    let output = match output {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            bail!("room update needs curl, which is not on PATH")
        }
        result => result.context("run curl")?,
    };
    if !output.status.success() {
        bail!(
            "could not find the latest room release: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let answer = String::from_utf8_lossy(&output.stdout);
    feed.parse(&answer).with_context(|| {
        let shown: String = answer.chars().take(80).collect();
        format!("could not find the latest room release: unexpected answer {shown:?}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keypair() -> minisign::KeyPair {
        minisign::KeyPair::generate_unencrypted_keypair().unwrap()
    }

    fn public_text(keypair: &minisign::KeyPair) -> String {
        keypair.pk.to_box().unwrap().into_string()
    }

    fn sign(keypair: &minisign::KeyPair, data: &[u8]) -> String {
        minisign::sign(None, &keypair.sk, std::io::Cursor::new(data), None, None)
            .unwrap()
            .into_string()
    }

    #[test]
    fn versions_order_numerically() {
        assert!(Version::parse("v0.10.0").unwrap() > Version::parse("0.9.9").unwrap());
        assert_eq!(Version::parse("v1.2.3").unwrap().to_string(), "1.2.3");
        for text in ["0.5", "0.5.0-rc1", "v", "", "0.5.0.1", "v 0.5.0", "-1.0.0"] {
            assert_eq!(Version::parse(text), None, "{text:?}");
        }
    }

    #[test]
    fn tag_from_redirect_accepts_only_this_repositorys_tags() {
        assert_eq!(
            tag_from_redirect("https://github.com/abendrothj/room/releases/tag/v0.6.0\n"),
            Version::parse("0.6.0")
        );
        for url in [
            "https://github.com/someone/room/releases/tag/v0.6.0",
            "https://github.com/abendrothj/room/releases/tag/v0.6.0-rc1",
            "https://github.com/abendrothj/room/releases/tag/",
            "<html>",
            "",
        ] {
            assert_eq!(tag_from_redirect(url), None, "{url:?}");
        }
    }

    #[test]
    fn checksum_for_is_strict() {
        let digest = "a".repeat(64);
        let manifest = format!(
            "{digest}  room-x.tar.gz\n{}  room-y.tar.gz\n",
            "b".repeat(64)
        );
        assert_eq!(checksum_for(&manifest, "room-x.tar.gz").unwrap(), digest);
        assert!(checksum_for(&manifest, "room-z.tar.gz").is_err());
        let duplicate = format!("{digest}  room-x.tar.gz\n{digest}  room-x.tar.gz\n");
        assert!(checksum_for(&duplicate, "room-x.tar.gz").is_err());
        assert!(checksum_for("abc  room-x.tar.gz\n", "room-x.tar.gz").is_err());
        assert!(checksum_for(&format!("{digest} room-x.tar.gz\n"), "room-x.tar.gz").is_err());
        let not_hex = format!("{}  room-x.tar.gz\n", "g".repeat(64));
        assert!(checksum_for(&not_hex, "room-x.tar.gz").is_err());
    }

    #[test]
    fn verify_manifest_accepts_a_signed_manifest_and_rejects_a_changed_one() {
        let keys = keypair();
        let signature = sign(&keys, b"a  room-x\n");
        assert!(verify_manifest(b"a  room-x\n", &signature, &public_text(&keys)).is_ok());
        assert!(verify_manifest(b"b  room-x\n", &signature, &public_text(&keys)).is_err());
        assert!(verify_manifest(b"a  room-x\n", &signature, &public_text(&keypair())).is_err());
    }

    #[test]
    fn embedded_public_key_is_the_release_key() {
        assert!(RELEASE_PUBLIC_KEY.contains("AF15B6F86449E8D3"));
        let keys = keypair();
        let signature = sign(&keys, b"a  room-x\n");
        assert!(verify_manifest(b"a  room-x\n", &signature, RELEASE_PUBLIC_KEY).is_err());
    }

    #[test]
    fn formula_version_reads_the_version_line() {
        let formula = "class Room < Formula\n  desc \"room\"\n  version \"0.6.0\"\n  url \"x\"\n";
        assert_eq!(Feed::Homebrew.parse(formula), Version::parse("0.6.0"));
        for text in [
            "",
            "class Room < Formula\n  version \"0.6",
            "  version \"0.6.0-rc1\"\n",
            "<html>404</html>",
        ] {
            assert_eq!(Feed::Homebrew.parse(text), None, "{text:?}");
        }
    }

    #[test]
    fn crates_index_skips_yanked_and_pre_releases() {
        let index = concat!(
            r#"{"name":"roomtree","vers":"0.4.0","yanked":false}"#,
            "\n",
            r#"{"name":"roomtree","vers":"0.6.0","yanked":true}"#,
            "\n",
            r#"{"name":"roomtree","vers":"0.7.0-rc1","yanked":false}"#,
            "\n",
            r#"{"name":"roomtree","vers":"0.5.0","yanked":false}"#,
            "\n",
            r#"{"name":"roomtree","vers":"0.5"#,
        );
        assert_eq!(Feed::Crates.parse(index), Version::parse("0.5.0"));
        assert_eq!(Feed::Crates.parse(""), None);
    }

    #[test]
    fn crates_feed_follows_the_index_path_rule() {
        // crates.io files a name of four or more characters under its first
        // two characters, then its next two.
        let name = env!("CARGO_PKG_NAME");
        assert_eq!(
            Feed::Crates.url(),
            format!(
                "https://index.crates.io/{}/{}/{name}",
                &name[..2],
                &name[2..4]
            )
        );
    }

    #[test]
    fn github_feed_reads_the_latest_release_redirect() {
        assert_eq!(
            Feed::GitHub.parse("https://github.com/abendrothj/room/releases/tag/v0.6.0"),
            Version::parse("0.6.0")
        );
        assert_eq!(Feed::GitHub.parse(""), None);
    }

    #[test]
    fn sha256_hex_matches_a_known_digest() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
