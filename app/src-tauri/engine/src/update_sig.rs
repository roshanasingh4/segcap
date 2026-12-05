//! Checks an update bundle against its signature.
//!
//! Used in two places. The app runs it on every downloaded bundle, in
//! addition to the updater plugin's own check (`update::check_download`):
//! the version binding then does not depend on a configuration switch.
//! The release pipeline runs it (`segcap-verify-update`, see src/bin) on
//! what it just signed, with the public key it baked into that very build,
//! before anything is published: a key pair that does not match would
//! otherwise ship an app that can never update again.
//!
//! Formats are the Tauri CLI's: the public key and the `.sig` file are each
//! the base64 of a minisign text file, and the signature's trusted comment
//! ends in `version:<version>`.

use base64::Engine;
use minisign_verify::{PublicKey, Signature};

fn text(b64: &str, what: &str) -> Result<String, String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .map_err(|e| format!("{what} is not base64 ({e})"))?;
    String::from_utf8(bytes).map_err(|_| format!("{what} is not text"))
}

/// The version a signature was made for, from its trusted comment
/// (tab separated `key:value` fields).
fn signed_version(trusted_comment: &str) -> Option<&str> {
    trusted_comment
        .split('\t')
        .find_map(|field| field.strip_prefix("version:"))
}

/// Verifies `bundle` against `signature` (the contents of the `.sig` file)
/// with `pubkey`, and that the signature was made for `version`. A
/// signature that names no version always fails, whatever the updater
/// plugin is configured to accept (`requireSignedVersion`).
pub fn verify_bundle(
    bundle: &[u8],
    signature: &str,
    pubkey: &str,
    version: &str,
) -> Result<(), String> {
    let public_key = PublicKey::decode(&text(pubkey, "the public key")?)
        .map_err(|e| format!("the public key cannot be read ({e})"))?;
    let signature = Signature::decode(&text(signature, "the signature")?)
        .map_err(|e| format!("the signature cannot be read ({e})"))?;
    public_key
        .verify(bundle, &signature, true)
        .map_err(|e| format!("the signature does not match the bundle and public key ({e})"))?;
    // Only now is the trusted comment trusted.
    let signed = signed_version(signature.trusted_comment()).ok_or(
        "the signature names no version; sign with a Tauri CLI that records it (2.13 or later)",
    )?;
    let same = match (
        semver::Version::parse(signed.trim_start_matches('v')),
        semver::Version::parse(version.trim_start_matches('v')),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => signed == version,
    };
    if same {
        Ok(())
    } else {
        Err(format!(
            "the signature was made for version {signed}, not {version}"
        ))
    }
}

/// Signing for tests, here and in `update`.
#[cfg(test)]
pub(crate) mod testkit {
    use base64::Engine;
    use std::io::Cursor;

    pub fn b64(s: String) -> String {
        base64::engine::general_purpose::STANDARD.encode(s)
    }

    /// A key pair that exists for one test only, and a signature made the
    /// way the Tauri CLI makes one. Returns (public key, signature).
    pub fn signed(data: &[u8], comment: &str) -> (String, String) {
        let pair = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
        let sig = minisign::sign(
            None,
            &pair.sk,
            Cursor::new(data),
            Some(comment),
            Some("signature from tauri secret key"),
        )
        .unwrap();
        (
            b64(pair.pk.to_box().unwrap().to_string()),
            b64(sig.to_string()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::testkit::{b64, signed};
    use super::*;

    const COMMENT: &str =
        "timestamp:1800000000\tfile:segcap_0.2.0-canary.7_x64-setup.exe\tversion:0.2.0-canary.7";

    #[test]
    fn a_good_signature_for_the_right_version_passes() {
        let (pubkey, sig) = signed(b"installer bytes", COMMENT);
        verify_bundle(b"installer bytes", &sig, &pubkey, "0.2.0-canary.7").unwrap();
        // The .sig file may end in a newline.
        verify_bundle(
            b"installer bytes",
            &format!("{sig}\n"),
            &pubkey,
            "v0.2.0-canary.7",
        )
        .unwrap();
    }

    #[test]
    fn changed_bytes_another_key_or_another_version_fail() {
        let (pubkey, sig) = signed(b"installer bytes", COMMENT);
        let e = verify_bundle(b"installer bytez", &sig, &pubkey, "0.2.0-canary.7").unwrap_err();
        assert!(e.contains("does not match"), "{e}");
        let (other_key, _) = signed(b"installer bytes", COMMENT);
        assert!(verify_bundle(b"installer bytes", &sig, &other_key, "0.2.0-canary.7").is_err());
        // An old bundle offered under a newer version number.
        let e = verify_bundle(b"installer bytes", &sig, &pubkey, "0.2.0-canary.8").unwrap_err();
        assert!(e.contains("made for version 0.2.0-canary.7"), "{e}");
    }

    #[test]
    fn a_signature_without_a_version_fails() {
        let (pubkey, sig) = signed(b"x", "timestamp:1800000000\tfile:segcap-setup.exe");
        let e = verify_bundle(b"x", &sig, &pubkey, "0.2.0").unwrap_err();
        assert!(e.contains("names no version"), "{e}");
    }

    #[test]
    fn garbage_is_an_error_not_a_panic() {
        let (pubkey, sig) = signed(b"x", COMMENT);
        assert!(verify_bundle(b"x", "not base64 !", &pubkey, "0.2.0").is_err());
        assert!(verify_bundle(b"x", &sig, "", "0.2.0").is_err());
        assert!(verify_bundle(b"x", &b64("hello".into()), &pubkey, "0.2.0").is_err());
    }
}
