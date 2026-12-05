//! `segcap-verify-update <bundle> <bundle.sig> <version>`
//!
//! Exits 0 if the bundle verifies against the signature file with the
//! public key in the environment variable `SEGCAP_UPDATER_PUBKEY` and the
//! signature was made for that version; prints why and exits 1 otherwise.
//! The release pipeline runs it before publishing (docs/release.md).

use segcap_app_engine::update_sig::verify_bundle;
use std::process::ExitCode;

fn run() -> Result<String, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [bundle, signature, version] = args.as_slice() else {
        return Err("usage: segcap-verify-update <bundle> <bundle.sig> <version>".into());
    };
    let pubkey = std::env::var("SEGCAP_UPDATER_PUBKEY")
        .ok()
        .filter(|k| !k.trim().is_empty())
        .ok_or("SEGCAP_UPDATER_PUBKEY is not set")?;
    let bytes = std::fs::read(bundle).map_err(|e| format!("read {bundle}: {e}"))?;
    let sig = std::fs::read_to_string(signature).map_err(|e| format!("read {signature}: {e}"))?;
    verify_bundle(&bytes, &sig, &pubkey, version)?;
    Ok(format!(
        "{bundle}: signature is valid for version {version} and the configured public key"
    ))
}

fn main() -> ExitCode {
    match run() {
        Ok(message) => {
            println!("{message}");
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("segcap-verify-update: {message}");
            ExitCode::FAILURE
        }
    }
}
