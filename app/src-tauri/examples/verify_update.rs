//! Release tool, not part of the app: checks an updater signature the way Konak's updater does,
//! before `app/scripts/release.ps1` writes latest.json. Prints the signature's trusted comment.
//!
//!   cargo run --example verify_update -- <pubkey (tauri.conf.json, base64)> <installer> <installer.sig>

use base64::Engine;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [pubkey, file, sig] = args.as_slice() else {
        eprintln!("usage: verify_update <pubkey base64> <installer> <installer.sig>");
        std::process::exit(2);
    };
    match verify(pubkey, file, sig) {
        Ok(comment) => println!("{comment}"),
        Err(e) => {
            eprintln!("signature check failed: {e}");
            std::process::exit(1);
        }
    }
}

fn verify(pubkey: &str, file: &str, sig: &str) -> Result<String, String> {
    let b64 = base64::engine::general_purpose::STANDARD;
    let text = |s: &str| b64.decode(s.trim()).map_err(|e| e.to_string()).and_then(|b| String::from_utf8(b).map_err(|e| e.to_string()));
    let key = minisign_verify::PublicKey::decode(&text(pubkey)?).map_err(|e| e.to_string())?;
    let signature = minisign_verify::Signature::decode(&text(&std::fs::read_to_string(sig).map_err(|e| e.to_string())?)?).map_err(|e| e.to_string())?;
    let data = std::fs::read(file).map_err(|e| e.to_string())?;
    // Only prehashed signatures, as `tauri signer sign` makes them.
    key.verify(&data, &signature, false).map_err(|e| e.to_string())?;
    Ok(signature.trusted_comment().to_string())
}
