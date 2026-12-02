//! Hex digests used by the Minecraft package.

use sha1::{Digest as Sha1Digest, Sha1};
use sha2::{Sha256, Sha512};

/// Raw SHA-256 hex digest of a byte slice.
pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

/// Lowercase SHA-512 hex digest of a byte slice.
pub fn sha512_hex(data: &[u8]) -> String {
    let mut hasher = Sha512::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

/// Lowercase SHA-1 hex digest of a byte slice.
pub fn sha1_hex(data: &[u8]) -> String {
    let mut hasher = Sha1::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

/// Lowercase MD5 hex digest of a byte slice.
///
/// MD5 is collision-broken; it is used only as a transport-integrity check for
/// third-party content (Technic Solder) where the sender reports an MD5, never
/// as an authenticity guarantee.
pub fn md5_hex(data: &[u8]) -> String {
    use md5::Digest as _;
    let mut hasher = md5::Md5::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agora_core::download::{
        md5_hex as core_md5, sha1_hex as core_sha1, sha256_hex as core_sha256,
        sha512_hex as core_sha512,
    };

    #[test]
    fn hex_digests_match_core() {
        for input in [b"".as_slice(), b"abc", b"\0\x01\x80\xff"] {
            assert_eq!(sha1_hex(input), core_sha1(input));
            assert_eq!(sha256_hex(input), core_sha256(input));
            assert_eq!(sha512_hex(input), core_sha512(input));
            assert_eq!(md5_hex(input), core_md5(input));
        }
    }
}
