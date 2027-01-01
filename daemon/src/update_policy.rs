//! One decision for the GUI, standalone daemon and administrator-installed worker.
use crate::{
    commands::{self, err, R},
    state::AppState,
};
use serde_json::{json, Value};

const PREFERENCE: &str = "update_mode_v2";
const CONSENT: &str = "seller_component_consent_v1";
pub const OFFICIAL: bool = option_env!("ASALE_OFFICIAL_RELEASE").is_some();

fn resolve<'a>(saved: &'a str, seller: bool, official: bool, env: Option<&str>) -> &'a str {
    // Environment can restrict background activity, never grant installation rights.
    if matches!(env, Some("off" | "0" | "false")) {
        return "off";
    }
    match saved {
        "default" if !official || !seller => "notify",
        "default" | "auto" if official && env != Some("notify") => "auto",
        "notify" | "auto" | "default" => "notify",
        _ => "off",
    }
}

pub async fn migrate(state: &AppState) -> anyhow::Result<()> {
    if state.store.get_setting(PREFERENCE).await?.is_none() {
        let mode = match state.store.get_setting("auto_update").await?.as_deref() {
            Some("0") => "off",
            _ => "default",
        };
        if commands::publish_wanted(state).await {
            state.store.set_setting(CONSENT, "existing").await?;
        } else {
            asale_client_core::cloak::clear_download(std::path::Path::new(
                &crate::state::data_dir(),
            ));
        }
        state.store.set_setting(PREFERENCE, mode).await?;
    }
    // Old privileged helpers must not use the unsigned update path on upgrade.
    state.store.set_setting("auto_update", "0").await?;
    Ok(())
}

pub async fn consented(state: &AppState) -> bool {
    matches!(state.store.get_setting(CONSENT).await, Ok(Some(v)) if v == "yes" || v == "existing")
}

pub async fn consent(state: &AppState) -> R<Value> {
    state.store.set_setting(CONSENT, "yes").await.map_err(err)?;
    Ok(Value::Bool(true))
}

pub async fn policy(state: &AppState) -> R<Value> {
    let saved = state
        .store
        .get_setting(PREFERENCE)
        .await
        .map_err(err)?
        .unwrap_or_else(|| "off".into());
    let seller = commands::publish_wanted(state).await;
    let env = std::env::var("ASALE_AUTO_UPDATE")
        .ok()
        .map(|s| s.trim().to_ascii_lowercase());
    let mode = resolve(&saved, seller, OFFICIAL, env.as_deref());
    let default_mode = resolve("default", seller, OFFICIAL, env.as_deref());
    Ok(
        json!({"mode": mode, "default_mode": default_mode, "preference": saved, "selling": seller, "official": OFFICIAL,
        "restricted": matches!(env.as_deref(), Some("off" | "0" | "false" | "notify")),
        "consent": consented(state).await, "cloak": asale_client_core::cloak::status()}),
    )
}

pub async fn save(state: &AppState, value: &str) -> R<Value> {
    if !matches!(value, "off" | "default" | "notify" | "auto") {
        return Err("Invalid update mode".into());
    }
    if value == "auto" && !OFFICIAL {
        return Err("Source builds require manual updates".into());
    }
    state
        .store
        .set_setting(PREFERENCE, value)
        .await
        .map_err(err)?;
    policy(state).await
}

pub fn reserved(key: &str) -> bool {
    matches!(key, PREFERENCE | CONSENT | "auto_update")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn policy_matrix() {
        assert_eq!(resolve("default", false, true, None), "notify");
        assert_eq!(resolve("default", true, true, None), "auto");
        assert_eq!(resolve("auto", false, true, None), "auto");
        for seller in [true, false] {
            assert_eq!(resolve("off", seller, true, None), "off");
            assert_eq!(resolve("notify", seller, true, None), "notify");
            assert_eq!(resolve("invalid", seller, true, None), "off");
            for mode in ["auto", "default"] {
                assert_eq!(resolve(mode, seller, false, None), "notify");
                assert_eq!(resolve(mode, seller, true, Some("off")), "off");
                assert_eq!(resolve(mode, seller, true, Some("notify")), "notify");
            }
        }
    }
}
