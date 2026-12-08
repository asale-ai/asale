//! Host for the signed Claude Code fingerprint module.
//!
//! The fingerprint a Claude subscription request needs is not part of this
//! repository. It ships as a `.wasm` built from a private crate, published
//! next to a manifest signed with an Ed25519 key whose public half is pinned
//! into release builds (`ASALE_CLOAK_PUBKEY`). This crate:
//!
//! 1. checks the manifest's signature, its ABI and the module's SHA-256
//!    ([`Cloak::load`]);
//! 2. runs the module in [wasmi] — an interpreter. The module imports
//!    nothing, so it cannot touch the file system, the network or the clock;
//!    every input, randomness included, is handed to it by the caller;
//! 3. bounds each call by fuel and memory, so a broken module fails one
//!    request rather than hanging the daemon.
//!
//! # ABI v1
//!
//! * `abi_version() -> u32`
//! * `alloc(len: u32) -> u32`
//! * `cloak(ptr: u32, len: u32) -> u64` — `(out_ptr << 32) | out_len`
//!
//! The input and output are JSON; see [`CloakRequest`] and [`CloakResult`].
//! A fresh instance is made per call, so nothing leaks from one request into
//! the next.

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The module ABI this host speaks.
pub const ABI_VERSION: u32 = 1;

/// The host's own capability level. A manifest with a higher `min_host` needs
/// a newer client and is skipped rather than half-run.
pub const HOST_LEVEL: u32 = 1;

/// Instruction budget for one call, before the per-byte allowance; see
/// [`Cloak::set_fuel_limit`]. Dressing costs ~250 fuel per input byte (a
/// 660 KB agentic request burns ~160M), so a call gets this floor plus
/// [`FUEL_PER_BYTE`] for every byte it is handed: a 10x margin either way.
pub const DEFAULT_FUEL: u64 = 100_000_000;
pub const FUEL_PER_BYTE: u64 = 2_500;
/// Linear memory one call may grow to (bodies with inline images run to tens
/// of megabytes, and the module holds a few copies while it re-encodes).
const MEMORY_LIMIT: usize = 1 << 30;

/// The file names a module is published under.
pub const MANIFEST_NAME: &str = "manifest.json";
pub const WASM_NAME: &str = "cloak.wasm";

/// The signed envelope: `signed` is the manifest as JSON *text*, so the bytes
/// the signature covers are exactly the bytes that were signed, with no
/// re-serialisation in between.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Envelope {
    pub signed: String,
    /// Base64 Ed25519 signature over `signed`'s UTF-8 bytes.
    pub sig: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    /// `YYYYMMDDHHMM`: newer builds always compare higher.
    pub version: u64,
    pub abi: u32,
    /// Lowercase hex SHA-256 of the `.wasm`.
    pub sha256: String,
    #[serde(default)]
    pub min_host: u32,
    #[serde(default = "default_name")]
    pub name: String,
}

fn default_name() -> String {
    WASM_NAME.to_string()
}

/// Parse a base64 Ed25519 public key.
pub fn parse_pubkey(b64: &str) -> Result<VerifyingKey, String> {
    let bytes = B64.decode(b64.trim()).map_err(|e| format!("cloak pubkey is not base64: {e}"))?;
    let arr: [u8; 32] = bytes.as_slice().try_into().map_err(|_| "cloak pubkey must be 32 bytes".to_string())?;
    VerifyingKey::from_bytes(&arr).map_err(|e| format!("cloak pubkey is not an Ed25519 key: {e}"))
}

/// Check an envelope's signature and return the manifest inside it. Says
/// nothing about any `.wasm` yet — [`Cloak::load`] checks that against
/// [`Manifest::sha256`].
pub fn verify_manifest(envelope: &[u8], key: &VerifyingKey) -> Result<Manifest, String> {
    let env: Envelope = serde_json::from_slice(envelope).map_err(|e| format!("manifest envelope: {e}"))?;
    let sig = B64.decode(env.sig.trim()).map_err(|e| format!("manifest sig is not base64: {e}"))?;
    let sig = Signature::from_slice(&sig).map_err(|e| format!("manifest sig: {e}"))?;
    key.verify(env.signed.as_bytes(), &sig).map_err(|_| "manifest signature does not verify".to_string())?;
    let m: Manifest = serde_json::from_str(&env.signed).map_err(|e| format!("manifest: {e}"))?;
    if m.abi != ABI_VERSION {
        return Err(format!("module ABI {} (this client speaks {ABI_VERSION})", m.abi));
    }
    if m.min_host > HOST_LEVEL {
        return Err(format!("module needs host level {} (this client is {HOST_LEVEL})", m.min_host));
    }
    Ok(m)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// A verified, compiled module.
#[derive(Clone)]
pub struct Cloak {
    engine: wasmi::Engine,
    module: wasmi::Module,
    manifest: Manifest,
    fuel: u64,
}

impl std::fmt::Debug for Cloak {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cloak").field("manifest", &self.manifest).finish()
    }
}

struct Limits {
    limits: wasmi::StoreLimits,
}

impl Cloak {
    /// Verify `envelope` with `key`, check `wasm` against it and compile it.
    pub fn load(envelope: &[u8], wasm: &[u8], key: &VerifyingKey) -> Result<Cloak, String> {
        let manifest = verify_manifest(envelope, key)?;
        let actual = sha256_hex(wasm);
        if !actual.eq_ignore_ascii_case(manifest.sha256.trim()) {
            return Err(format!("module digest {actual} does not match the signed {}", manifest.sha256));
        }
        let mut config = wasmi::Config::default();
        config.consume_fuel(true);
        let engine = wasmi::Engine::new(&config);
        let module = wasmi::Module::new(&engine, wasm).map_err(|e| format!("module does not compile: {e}"))?;
        if module.imports().len() != 0 {
            return Err("module imports host functions; ABI v1 modules import nothing".into());
        }
        let cloak = Cloak { engine, module, manifest, fuel: DEFAULT_FUEL };
        // The signed ABI and the one the module itself reports must agree.
        let (mut store, instance) = cloak.instantiate(cloak.fuel)?;
        let abi = instance
            .get_typed_func::<(), u32>(&store, "abi_version")
            .and_then(|f| f.call(&mut store, ()))
            .map_err(|e| format!("abi_version: {e}"))?;
        if abi != ABI_VERSION {
            return Err(format!("module reports ABI {abi}, manifest says {ABI_VERSION}"));
        }
        Ok(cloak)
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    pub fn version(&self) -> u64 {
        self.manifest.version
    }

    pub fn sha256(&self) -> &str {
        &self.manifest.sha256
    }

    /// Change the per-call instruction floor (tests use a small one).
    pub fn set_fuel_limit(&mut self, fuel: u64) {
        self.fuel = fuel;
    }

    fn instantiate(&self, fuel: u64) -> Result<(wasmi::Store<Limits>, wasmi::Instance), String> {
        let limits = wasmi::StoreLimitsBuilder::new().memory_size(MEMORY_LIMIT).instances(1).build();
        let mut store = wasmi::Store::new(&self.engine, Limits { limits });
        store.limiter(|l| &mut l.limits);
        store.set_fuel(fuel).map_err(|e| format!("fuel: {e}"))?;
        let linker = wasmi::Linker::<Limits>::new(&self.engine);
        let instance =
            linker.instantiate_and_start(&mut store, &self.module).map_err(|e| format!("instantiate: {e}"))?;
        Ok((store, instance))
    }

    /// Run the module on raw input JSON and return its raw output JSON.
    pub fn call_raw(&self, input: &[u8]) -> Result<Vec<u8>, String> {
        self.call_raw_metered(input).map(|(out, _)| out)
    }

    /// [`Cloak::call_raw`], also reporting the fuel the call burnt.
    pub fn call_raw_metered(&self, input: &[u8]) -> Result<(Vec<u8>, u64), String> {
        let fuel = self.fuel.saturating_add((input.len() as u64).saturating_mul(FUEL_PER_BYTE));
        let (mut store, instance) = self.instantiate(fuel)?;
        let memory = instance.get_memory(&store, "memory").ok_or("module exports no memory")?;
        let alloc = instance.get_typed_func::<u32, u32>(&store, "alloc").map_err(|e| format!("alloc: {e}"))?;
        let cloak = instance.get_typed_func::<(u32, u32), u64>(&store, "cloak").map_err(|e| format!("cloak: {e}"))?;
        let len = u32::try_from(input.len()).map_err(|_| "input too large")?;
        let ptr = alloc.call(&mut store, len).map_err(|e| format!("alloc: {e}"))?;
        memory.write(&mut store, ptr as usize, input).map_err(|e| format!("write input: {e}"))?;
        let packed = cloak.call(&mut store, (ptr, len)).map_err(|e| format!("cloak: {e}"))?;
        let (out_ptr, out_len) = ((packed >> 32) as usize, (packed & 0xffff_ffff) as usize);
        let mut out = vec![0u8; out_len];
        memory.read(&store, out_ptr, &mut out).map_err(|e| format!("read output: {e}"))?;
        let burnt = fuel.saturating_sub(store.get_fuel().unwrap_or(0));
        Ok((out, burnt))
    }

    /// Run one request through the module.
    pub fn call(&self, req: &CloakRequest) -> Result<CloakResult, String> {
        let raw = self.call_raw(&serde_json::to_vec(&req.wire()).map_err(|e| e.to_string())?)?;
        let out: WireOut = serde_json::from_slice(&raw).map_err(|e| format!("module output: {e}"))?;
        if let Some(e) = out.error {
            return Err(format!("module: {e}"));
        }
        let body = match out.body_b64 {
            Some(b) => Some(B64.decode(b.as_bytes()).map_err(|e| format!("module body: {e}"))?),
            None => None,
        };
        Ok(CloakResult { body, headers: out.headers, drop_headers: out.drop_headers, cloaked: out.cloaked, tool_names: out.tool_names })
    }
}

/// Which request shape is being dressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    ClaudeMessages,
    ClaudeCountTokens,
}

impl Op {
    fn as_str(self) -> &'static str {
        match self {
            Op::ClaudeMessages => "claude_messages",
            Op::ClaudeCountTokens => "claude_count_tokens",
        }
    }
}

/// One request to dress. Everything random or time-dependent is the caller's
/// to provide: the module has no entropy and no clock.
#[derive(Debug, Clone)]
pub struct CloakRequest {
    pub op: Op,
    pub body: Vec<u8>,
    /// The serving account's stable session (empty: no `metadata.user_id`).
    pub session_id: String,
    /// The bearer is a subscription OAuth token rather than an API key.
    pub oauth: bool,
    pub now_unix: u64,
    /// Per-install secret the stable device id is derived from.
    pub install_seed: String,
    /// Fresh per request: becomes `x-client-request-id`.
    pub nonce: [u8; 16],
    pub claude_code_version: String,
}

impl CloakRequest {
    fn wire(&self) -> serde_json::Value {
        serde_json::json!({
            "op": self.op.as_str(),
            "body_b64": B64.encode(&self.body),
            "session_id": self.session_id,
            "oauth": self.oauth,
            "now_unix": self.now_unix,
            "install_seed": self.install_seed,
            "nonce": self.nonce.iter().map(|b| format!("{b:02x}")).collect::<String>(),
            "versions": {"claude_code": self.claude_code_version},
            // Every caller of this host puts response tool names back from
            // [`CloakResult::tool_names`].
            "tool_aliases": true,
        })
    }

    /// The JSON this request is sent to the module as.
    pub fn to_wire_json(&self) -> Vec<u8> {
        serde_json::to_vec(&self.wire()).unwrap_or_default()
    }
}

#[derive(Debug, Deserialize)]
struct WireOut {
    #[serde(default)]
    body_b64: Option<String>,
    #[serde(default)]
    headers: Vec<(String, String)>,
    #[serde(default)]
    drop_headers: Vec<String>,
    #[serde(default)]
    cloaked: bool,
    #[serde(default)]
    tool_names: Vec<(String, String)>,
    #[serde(default)]
    error: Option<String>,
}

/// What the module answered.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CloakResult {
    /// The rewritten body, or `None` to send the body as it came.
    pub body: Option<Vec<u8>>,
    /// Headers to set, in order.
    pub headers: Vec<(String, String)>,
    /// Header names (case-insensitive) the caller must not forward itself.
    pub drop_headers: Vec<String>,
    /// Whether the body fingerprint went on.
    pub cloaked: bool,
    /// Tools the module renamed in the request, as `(sent name, original
    /// name)`. The caller must put the original back wherever the response
    /// names one of them (`tool_use` blocks), or the client sees a tool it
    /// never declared.
    pub tool_names: Vec<(String, String)>,
}

/// The module baked into this binary at build time, if release packaging set
/// `ASALE_CLOAK_BUNDLE_DIR`: `(manifest envelope, wasm)`. Source builds carry
/// none and fetch one at run time.
pub fn bundled() -> Option<(&'static [u8], &'static [u8])> {
    static MANIFEST: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/bundled-manifest.json"));
    static WASM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/bundled-cloak.wasm"));
    (!MANIFEST.is_empty() && !WASM.is_empty()).then_some((MANIFEST, WASM))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    /// A hand-written ABI v1 module: echoes its input back as the output.
    const ECHO_WAT: &str = r#"
        (module
          (memory (export "memory") 1)
          (global $top (mut i32) (i32.const 1024))
          (func (export "abi_version") (result i32) (i32.const 1))
          (func (export "alloc") (param $n i32) (result i32)
            (local $p i32)
            (local.set $p (global.get $top))
            (global.set $top (i32.add (global.get $top) (local.get $n)))
            (local.get $p))
          (func (export "cloak") (param $p i32) (param $n i32) (result i64)
            (i64.or (i64.shl (i64.extend_i32_u (local.get $p)) (i64.const 32))
                    (i64.extend_i32_u (local.get $n)))))
    "#;

    fn sign(key: &SigningKey, m: &Manifest) -> Vec<u8> {
        let signed = serde_json::to_string(m).unwrap();
        let sig = B64.encode(key.sign(signed.as_bytes()).to_bytes());
        serde_json::to_vec(&Envelope { signed, sig }).unwrap()
    }

    fn fixture() -> (SigningKey, Vec<u8>, Manifest) {
        let key = SigningKey::from_bytes(&[7u8; 32]);
        let wasm = wat::parse_str(ECHO_WAT).unwrap();
        let m = Manifest { version: 202612060000, abi: 1, sha256: sha256_hex(&wasm), min_host: 1, name: WASM_NAME.into() };
        (key, wasm, m)
    }

    #[test]
    fn loads_and_runs_a_signed_module() {
        let (key, wasm, m) = fixture();
        let cloak = Cloak::load(&sign(&key, &m), &wasm, &key.verifying_key()).unwrap();
        assert_eq!(cloak.version(), 202612060000);
        assert_eq!(cloak.call_raw(br#"{"hello":1}"#).unwrap(), br#"{"hello":1}"#);
        // Two calls do not share state.
        assert_eq!(cloak.call_raw(b"xy").unwrap(), b"xy");
    }

    #[test]
    fn rejects_wrong_key_tampered_wasm_and_newer_host() {
        let (key, wasm, m) = fixture();
        let other = SigningKey::from_bytes(&[8u8; 32]);
        assert!(Cloak::load(&sign(&key, &m), &wasm, &other.verifying_key()).unwrap_err().contains("signature"));

        let mut evil = wasm.clone();
        evil.push(0);
        assert!(Cloak::load(&sign(&key, &m), &evil, &key.verifying_key()).unwrap_err().contains("digest"));

        let future = Manifest { min_host: HOST_LEVEL + 1, ..m.clone() };
        assert!(Cloak::load(&sign(&key, &future), &wasm, &key.verifying_key()).unwrap_err().contains("host level"));

        let abi2 = Manifest { abi: 2, ..m };
        assert!(Cloak::load(&sign(&key, &abi2), &wasm, &key.verifying_key()).unwrap_err().contains("ABI"));
    }

    #[test]
    fn runaway_module_runs_out_of_fuel() {
        let key = SigningKey::from_bytes(&[7u8; 32]);
        let wasm = wat::parse_str(
            r#"(module (memory (export "memory") 1)
                 (func (export "abi_version") (result i32) (i32.const 1))
                 (func (export "alloc") (param i32) (result i32) (i32.const 0))
                 (func (export "cloak") (param i32 i32) (result i64) (loop (br 0)) (i64.const 0)))"#,
        )
        .unwrap();
        let m = Manifest { version: 1, abi: 1, sha256: sha256_hex(&wasm), min_host: 1, name: WASM_NAME.into() };
        let mut cloak = Cloak::load(&sign(&key, &m), &wasm, &key.verifying_key()).unwrap();
        cloak.set_fuel_limit(1_000_000);
        assert!(cloak.call_raw(b"{}").unwrap_err().contains("fuel"));
    }

    #[test]
    fn module_with_imports_is_refused() {
        let key = SigningKey::from_bytes(&[7u8; 32]);
        let wasm = wat::parse_str(r#"(module (import "env" "f" (func)))"#).unwrap();
        let m = Manifest { version: 1, abi: 1, sha256: sha256_hex(&wasm), min_host: 1, name: WASM_NAME.into() };
        assert!(Cloak::load(&sign(&key, &m), &wasm, &key.verifying_key()).unwrap_err().contains("imports"));
    }
}
