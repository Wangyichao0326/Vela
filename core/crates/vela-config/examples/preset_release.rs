//! Offline publisher for the deployment's signed provider catalog.
use std::{env, error::Error, fs, io::Write, path::Path};

use base64::{Engine, engine::general_purpose::STANDARD};
use ring::{
    rand::SystemRandom,
    signature::{Ed25519KeyPair, KeyPair},
};

type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;

fn write_new(path: &Path, bytes: &[u8]) -> Result {
    let parent = path.parent().ok_or("missing parent directory")?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist_noclobber(path)?;
    Ok(())
}

fn load_key(bytes: &[u8]) -> Result<Ed25519KeyPair> {
    Ed25519KeyPair::from_pkcs8(bytes).map_err(|_| "invalid Ed25519 PKCS#8 key".into())
}

fn main() -> Result {
    let args: Vec<_> = env::args().skip(1).collect();
    match args.as_slice() {
        [action, key] if action == "keygen" => {
            let bytes = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
                .map_err(|_| "could not generate signing key")?;
            let pair = load_key(bytes.as_ref())?;
            write_new(Path::new(key), bytes.as_ref())?;
            println!(
                "VELA_PRESET_PUBLIC_KEY={}",
                STANDARD.encode(pair.public_key().as_ref())
            );
        }
        [action, key, input, output] if action == "sign" => {
            let payload = fs::read_to_string(input)?;
            vela_config::validate_preset_release(&payload)?;
            let pair = load_key(&fs::read(key)?)?;
            let signature = STANDARD.encode(pair.sign(payload.as_bytes()));
            let bytes = serde_json::to_vec(
                &serde_json::json!({ "payload":payload,"signature":signature }),
            )?;
            if bytes.len() > 1024 * 1024 {
                return Err("provider catalog exceeds 1 MiB".into());
            }
            write_new(Path::new(output), &bytes)?;
        }
        _ => {
            return Err(
                "usage: preset_release keygen KEY | sign KEY INPUT.toml OUTPUT.json".into(),
            );
        }
    }
    Ok(())
}
