//! Independent Ed25519 verification shared by the GUI, CLI and system updater.
//! The unsigned discovery feed only tells us which version to ask for.
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use ed25519_dalek::{Signature, VerifyingKey};
use serde::Deserialize;
use std::{collections::HashSet, time::Duration};

pub const ENVELOPE: &str = "asale-update-v1.json";
const PUBLIC_KEY: &str = include_str!("update-key.b64");
const MAX_METADATA: usize = 128 * 1024;

#[derive(Deserialize)]
struct Envelope {
    signed: String,
    signature: String,
}

#[derive(Deserialize)]
pub struct Manifest {
    #[serde(rename = "type")]
    kind: String,
    pub version: String,
    pub builds: Vec<Asset>,
}
#[derive(Clone, Debug, Deserialize)]
pub struct Asset {
    pub id: String,
    pub name: String,
    pub size: u64,
    pub sha256: String,
    #[serde(skip)]
    pub url: String,
    #[serde(skip)]
    pub mirror: String,
}

fn valid_version(v: &str) -> bool {
    v.split('.').count() == 3
        && v.split('.')
            .all(|s| s.parse::<u32>().is_ok_and(|n| n.to_string() == s))
}
fn sources(version: &str, name: &str) -> [String; 2] {
    [
        format!("https://asale.ai/dl/p/v{version}/{name}"),
        format!("https://github.com/asale-ai/asale/releases/download/v{version}/{name}"),
    ]
}

pub fn verify(bytes: &[u8], expected: &str) -> Result<Manifest> {
    let raw = STANDARD.decode(PUBLIC_KEY.trim())?;
    let public = VerifyingKey::try_from(raw.as_slice())?;
    verify_with(bytes, expected, &public)
}
fn verify_with(bytes: &[u8], expected: &str, public: &VerifyingKey) -> Result<Manifest> {
    ensure!(
        bytes.len() <= MAX_METADATA && valid_version(expected),
        "Invalid release metadata"
    );
    let envelope: Envelope = serde_json::from_slice(bytes)?;
    let signature = Signature::from_slice(&STANDARD.decode(envelope.signature)?)?;
    public
        .verify_strict(envelope.signed.as_bytes(), &signature)
        .context("Invalid release signature")?;
    let mut manifest: Manifest = serde_json::from_str(&envelope.signed)?;
    ensure!(
        manifest.kind == "asale-update-v1"
            && manifest.version == expected
            && !manifest.builds.is_empty(),
        "Wrong release"
    );
    let mut ids = HashSet::new();
    let mut names = HashSet::new();
    for asset in &mut manifest.builds {
        ensure!(
            ids.insert(asset.id.clone()) && names.insert(asset.name.clone()),
            "Duplicate release asset"
        );
        ensure!(
            !asset.name.is_empty()
                && !asset.name.starts_with('.')
                && asset
                    .name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c)),
            "Invalid release filename"
        );
        ensure!(
            asset.size > 0
                && asset.sha256.len() == 64
                && asset.sha256.bytes().all(|c| c.is_ascii_hexdigit()),
            "Incomplete release metadata"
        );
        [asset.url, asset.mirror] = sources(expected, &asset.name);
    }
    Ok(manifest)
}

pub async fn signed_release(version: &str) -> Result<(Manifest, Vec<u8>)> {
    ensure!(valid_version(version), "Invalid release version");
    let mut last = String::new();
    for url in sources(version, ENVELOPE) {
        let response = async {
            let mut res = crate::http::plain()
                .get(url)
                .timeout(Duration::from_secs(20))
                .send()
                .await?
                .error_for_status()?;
            let mut body = Vec::new();
            while let Some(chunk) = res.chunk().await? {
                ensure!(
                    body.len() + chunk.len() <= MAX_METADATA,
                    "Release manifest too large"
                );
                body.extend_from_slice(&chunk);
            }
            Ok::<_, anyhow::Error>((verify(&body, version)?, body))
        }
        .await;
        match response {
            Ok(ok) => return Ok(ok),
            Err(e) => last = e.to_string(),
        }
    }
    anyhow::bail!("Unable to verify signed release {version}: {last}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use serde_json::json;
    #[test]
    fn only_the_expected_release_and_key_are_accepted() {
        let key = SigningKey::generate(&mut rand::rngs::OsRng);
        let signed=json!({"type":"asale-update-v1","version":"1.9.0","builds":[{"name":"a.zip","id":"cli-windows","size":33,"sha256":"e".repeat(64)}]}).to_string();
        let sig = STANDARD.encode(key.sign(signed.as_bytes()).to_bytes());
        let bytes = serde_json::to_vec(&json!({"signed":signed,"signature":sig})).unwrap();
        let public = key.verifying_key();
        assert_eq!(
            verify_with(&bytes, "1.9.0", &public).unwrap().builds[0].size,
            33
        );
        assert!(verify_with(&bytes, "1.9.1", &public).is_err());
        assert!(verify(&bytes, "1.9.0").is_err());
        assert!(verify_with(signed.as_bytes(), "1.9.0", &public).is_err());
        let altered = String::from_utf8(bytes).unwrap().replace("a.zip", "b.zip");
        assert!(verify_with(altered.as_bytes(), "1.9.0", &public).is_err());
        assert!(!valid_version("../1.9.0"));
    }
}
