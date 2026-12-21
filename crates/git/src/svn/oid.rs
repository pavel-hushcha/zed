//! Subversion revisions as [`Oid`]s.

use crate::{Oid, OidFormat, SHA1_HEX_LENGTH, SHA256_BYTE_LENGTH, decode_hex_digit};

/// Hex encoding of `"SVN\0"`, marking an [`Oid`] that holds a Subversion revision.
const SVN_REVISION_SUFFIX: &str = "53564e00";
const SVN_REVISION_DIGITS: usize = SHA1_HEX_LENGTH - SVN_REVISION_SUFFIX.len();

impl Oid {
    /// The all-zero SHA-1 id, which blame uses for lines that aren't committed yet.
    pub fn zero() -> Self {
        Self {
            bytes: [0; SHA256_BYTE_LENGTH],
            format: OidFormat::Sha1,
        }
    }

    /// Subversion identifies commits by revision number, which is encoded into a SHA-1
    /// sized id so that it can flow through the same code paths as git commits. The
    /// decimal digits come first so that UI which truncates SHAs still shows the revision.
    pub fn from_svn_revision(revision: u64) -> Self {
        let hex = format!("{revision:f<SVN_REVISION_DIGITS$}{SVN_REVISION_SUFFIX}");
        let mut bytes = [0u8; SHA256_BYTE_LENGTH];
        for (index, digit) in hex.bytes().filter_map(decode_hex_digit).enumerate() {
            if index % 2 == 0 {
                bytes[index / 2] = digit << 4;
            } else {
                bytes[index / 2] |= digit;
            }
        }
        Self {
            bytes,
            format: OidFormat::Sha1,
        }
    }

    pub fn svn_revision(&self) -> Option<u64> {
        if self.format != OidFormat::Sha1 {
            return None;
        }
        let hex = self.hex_string(SHA1_HEX_LENGTH);
        let digits = hex.strip_suffix(SVN_REVISION_SUFFIX)?.trim_end_matches('f');
        if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        digits.parse().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_svn_revisions() {
        let oid = Oid::from_svn_revision(1234);
        assert_eq!(oid.svn_revision(), Some(1234));
        assert_eq!(oid.display_short(), "r1234");
        assert!(oid.to_string().starts_with("1234ff"));
        assert_eq!(
            oid.to_string().parse::<Oid>().unwrap().svn_revision(),
            Some(1234)
        );
        assert_eq!(Oid::from_svn_revision(0).svn_revision(), Some(0));
        assert_eq!("abc1234".parse::<Oid>().unwrap().svn_revision(), None);
    }
}
