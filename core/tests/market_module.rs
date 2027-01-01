//! A separate process so the module slot and environment cannot affect other tests.
use asale_client_core::cloak::{self, SellerModule};
use base64::{engine::general_purpose::STANDARD, Engine};
use ed25519_dalek::{Signer, SigningKey};
use sha2::{Digest, Sha256};
use std::{fs, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn buyer_ignores_valid_cache_and_never_starts_a_refresh_worker() {
    if option_env!("ASALE_CLOAK_PUBKEY").is_some() {
        return;
    } // never override a release pin
    let root = std::env::temp_dir().join(format!("asale-seller-module-{}", uuid::Uuid::new_v4()));
    let cache = root.join("cloak");
    fs::create_dir_all(&cache).unwrap();
    let key = SigningKey::generate(&mut rand::rngs::OsRng);
    let wasm = wat::parse_str(
        r#"(module (memory (export "memory") 1)
      (func (export "abi_version") (result i32) i32.const 1)
      (func (export "alloc") (param i32) (result i32) i32.const 1024)
      (func (export "cloak") (param i32 i32) (result i64) i64.const 0))"#,
    )
    .unwrap();
    let hash = format!("{:x}", Sha256::digest(&wasm));
    let envelope = |version: u64| {
        let signed=serde_json::json!({"name":"cloak.wasm","abi":1,"version":version,"min_host":1,"sha256":hash}).to_string();
        let sig = STANDARD.encode(key.sign(signed.as_bytes()).to_bytes());
        serde_json::json!({"signed":signed,"sig":sig}).to_string()
    };
    fs::write(cache.join("manifest.json"), envelope(202612060000)).unwrap();
    fs::write(cache.join("cloak.wasm"), &wasm).unwrap();
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    std::env::set_var(
        "ASALE_DL_BASE",
        format!("http://{}", server.local_addr().unwrap()),
    );
    std::env::set_var(
        "ASALE_CLOAK_PUBKEY",
        STANDARD.encode(key.verifying_key().to_bytes()),
    );
    std::env::remove_var("ASALE_CLOAK_DIR");
    std::env::remove_var("ASALE_CLOAK");
    let mut module = SellerModule::default();
    module.reconcile(false, &root).await;
    assert!(!cloak::available());
    assert!(
        tokio::time::timeout(Duration::from_millis(100), server.accept())
            .await
            .is_err()
    );
    assert!(!cache.join("highest").exists());
    module.reconcile(true, &root).await;
    assert_eq!(cloak::status()["sha256"], hash);
    assert_eq!(cloak::version(), Some(202612060000));
    let (mut socket, _) = tokio::time::timeout(Duration::from_secs(3), server.accept())
        .await
        .unwrap()
        .unwrap();
    let mut buf = [0; 1024];
    let n = socket.read(&mut buf).await.unwrap();
    assert!(String::from_utf8_lossy(&buf[..n]).contains("/cloak/latest.json"));
    module.reconcile(true, &root).await;
    module.reconcile(false, &root).await;
    let body = envelope(202612070000);
    let _ = socket
        .write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .as_bytes(),
        )
        .await;
    assert!(!cache.join("cloak.wasm").exists());
    assert!(cache.join("highest").exists());
    std::env::set_var("ASALE_CLOAK", "off");
    module.reconcile(true, &root).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(150), server.accept())
            .await
            .is_err()
    );
    assert!(!cloak::available());
    fs::remove_dir_all(root).unwrap();
}
