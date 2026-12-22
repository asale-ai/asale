//! A single-use grant must survive neither replay nor a lost refresh response.
//! The durable claim is shared by all Claude aliases and never contains a token.
use crate::{keychain, publisher};
use anyhow::Result;
use asale_client_core::{
    discovery::{ClaudeRefreshError, RefreshedToken, ToolAdapter},
    store::{LocalStore, ToolRow},
};
use asale_protocol::ids::is_claude_family;
use sha2::{Digest, Sha256};

const ACCOUNT_ON_HOLD: &str = "account_on_hold";

fn grant_key(token: &str) -> String {
    format!("claude_refresh:{:x}", Sha256::digest(token.as_bytes()))
}

pub(crate) fn eligible(tool: &ToolRow) -> bool {
    tool.sell_enabled && tool.origin.as_deref() == Some("oauth")
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Retry {
    attempts: u8,
    after: i64,
}

/// Inference and refresh report the same vendor restriction. Record it
/// against the rejected grant so a new login cannot inherit the hold.
async fn hold_grant(store: &LocalStore, tool: &ToolRow, grant: &str) -> Result<()> {
    store.set_setting(&grant_key(grant), ACCOUNT_ON_HOLD).await?;
    if on_hold(store, tool).await? {
        store.disable_tool_sell(&tool.provider, &tool.account_id).await?;
    }
    Ok(())
}

pub(crate) async fn hold_rejected_login(store: &LocalStore, provider: &str, account: &str, access: &str) -> Result<()> {
    let Some(tool) = store.list_tools().await?.into_iter().find(|t| {
        t.provider == provider && t.account_id == account && t.origin.as_deref() == Some("oauth")
    }) else { return Ok(()) };
    let Some(grant) = keychain::get(&keychain::refresh_ref(provider, account))? else { return Ok(()) };
    if !grant.is_empty() && keychain::get(&tool.keychain_ref)?.as_deref() == Some(access) {
        hold_grant(store, &tool, &grant).await?;
    }
    Ok(())
}

/// Never replay after an interrupted write, crash or ambiguous network failure.
/// Only the owner of a successful atomic claim gets to call the provider.
pub(crate) async fn refresh(
    store: &LocalStore,
    tool: &ToolRow,
    adapter: &dyn ToolAdapter,
    token: &str,
    now: i64,
) -> Result<Option<RefreshedToken>> {
    if !eligible(tool) {
        return Ok(None);
    }
    let key = grant_key(token);
    let previous = store.get_setting(&key).await?;
    let attempts = match previous.as_deref() {
        None => 0,
        Some(value) => match serde_json::from_str::<Retry>(value) {
            Ok(r) if r.after <= now && r.attempts < 3 => r.attempts,
            _ => return Ok(None),
        },
    };
    if !store
        .claim_setting(&key, previous.as_deref(), "pending")
        .await?
    {
        return Ok(None);
    }
    match adapter.refresh_account(token, &tool.sell_proxy).await {
        Ok(t) => {
            // A login or removal during the request supersedes this result.
            if !keychain::replace_login(
                &tool.provider,
                &tool.account_id,
                Some(token),
                &t.access_token,
                t.refresh_token.as_deref().or(Some(token)),
            )? {
                return Ok(None);
            }
            if let Some(exp) = t.expires_at {
                store
                    .set_setting(
                        &publisher::exp_key(&tool.provider, &tool.account_id),
                        &exp.to_string(),
                    )
                    .await?;
            }
            if t.refresh_token.as_deref().is_none_or(|next| next == token) {
                store.delete_setting(&key).await?;
            } else {
                // Another alias may still hold the old, consumed grant.
                store.set_setting(&key, "rotated").await?;
            }
            Ok(Some(t))
        }
        Err(e) => {
            if matches!(e.downcast_ref(), Some(ClaudeRefreshError::AccountOnHold)) {
                hold_grant(store, tool, token).await?;
                tracing::warn!(provider = %tool.provider, "Claude account restricted, credential disabled");
                return Ok(None);
            }
            if let Some(ClaudeRefreshError::Retryable { retry_after }) = e.downcast_ref() {
                if attempts < 2 {
                    let delay = i64::try_from(*retry_after)
                        .unwrap_or(i64::MAX)
                        .max(300 << attempts);
                    let retry = Retry {
                        attempts: attempts + 1,
                        after: now.saturating_add(delay),
                    };
                    store
                        .set_setting(&key, &serde_json::to_string(&retry)?)
                        .await?;
                    tracing::warn!(provider = %tool.provider, delay, "Claude refresh deferred");
                    return Ok(None);
                }
            }
            // Never log a raw OAuth response, URL, or transport error.
            store.set_setting(&key, "requires_sign_in").await?;
            tracing::warn!(provider = %tool.provider, "Claude refresh stopped; sign in again");
            Ok(None)
        }
    }
}

/// A new login has a different grant, so it never inherits the old rejection.
async fn grant_state(store: &LocalStore, tool: &ToolRow) -> Result<Option<String>> {
    if !is_claude_family(&tool.provider) || tool.origin.as_deref() != Some("oauth") {
        return Ok(None);
    }
    let Some(token) = keychain::get(&keychain::refresh_ref(&tool.provider, &tool.account_id))?
    else {
        return Ok(None);
    };
    store.get_setting(&grant_key(&token)).await
}

pub(crate) async fn on_hold(store: &LocalStore, tool: &ToolRow) -> Result<bool> {
    Ok(grant_state(store, tool).await?.as_deref() == Some(ACCOUNT_ON_HOLD))
}

pub(crate) async fn blocked(store: &LocalStore, tool: &ToolRow) -> Result<bool> {
    Ok(grant_state(store, tool)
        .await?
        .is_some_and(|s| serde_json::from_str::<Retry>(&s).is_err()))
}

pub(crate) async fn may_poll(store: &LocalStore, tool: &ToolRow, now: i64) -> bool {
    if !is_claude_family(&tool.provider) {
        return true;
    }
    if !tool.sell_enabled {
        return false;
    }
    let key = publisher::exp_key(&tool.provider, &tool.account_id);
    let Ok(exp) = store.get_setting(&key).await else {
        return false;
    };
    if exp
        .and_then(|v| v.parse::<i64>().ok())
        .is_some_and(|at| at <= now)
    {
        return false;
    }
    !blocked(store, tool).await.unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use asale_client_core::{
        discovery::{parse_token_response, UpstreamSpec},
        Provider,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct Fake(AtomicUsize);

    #[async_trait::async_trait]
    impl ToolAdapter for Fake {
        fn provider(&self) -> Provider {
            Provider::Claude
        }
        fn upstream(&self) -> UpstreamSpec {
            unreachable!()
        }
        async fn refresh_with_http(
            &self,
            _: &reqwest::Client,
            token: &str,
        ) -> Result<RefreshedToken> {
            self.0.fetch_add(1, Ordering::Relaxed);
            let (status, body) = match token {
                "held" => (
                    400,
                    r#"{"error":"invalid_grant","error_description":"account_on_hold"}"#,
                ),
                "busy" => (429, "{}"),
                "broken" => (200, r#"{"refresh_token":"redact-me"}"#),
                "new" => (
                    200,
                    r#"{"access_token":"next","refresh_token":"rotated","expires_in":3600}"#,
                ),
                _ => (
                    400,
                    r#"{"error":"invalid_grant","error_description":"Refresh token expired"}"#,
                ),
            };
            let response = axum::http::Response::builder()
                .status(status)
                .header("retry-after", "900")
                .body(body)
                .unwrap();
            parse_token_response("claude", response.into()).await
        }
    }

    async fn account(store: &LocalStore) -> ToolRow {
        store
            .upsert_tool("claude", "test", "claude:test", &["oauth"], "oauth")
            .await
            .unwrap();
        store
            .set_tool_sell("claude", "test", true, 0)
            .await
            .unwrap();
        store.list_tools().await.unwrap().pop().unwrap()
    }

    #[test]
    fn inference_hold_only_applies_to_the_rejected_login() {
        crate::testenv::with_temp_data_dir("claude-inference-hold", || {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                let store = LocalStore::open(&format!("{}/hold.db", crate::state::data_dir())).await.unwrap();
                let tool = account(&store).await;
                keychain::set(&tool.keychain_ref, "live").unwrap();
                let reference = keychain::refresh_ref("claude", "test");
                keychain::set(&reference, "grant").unwrap();
                hold_rejected_login(&store, "claude", "test", "old").await.unwrap();
                assert!(!on_hold(&store, &tool).await.unwrap());
                hold_rejected_login(&store, "claude", "test", "live").await.unwrap();
                assert!(on_hold(&store, &tool).await.unwrap());
                keychain::set(&reference, "replacement").unwrap();
                assert!(!on_hold(&store, &tool).await.unwrap());
                assert!(!store.list_tools().await.unwrap()[0].sell_enabled);
            });
        });
    }

    #[test]
    fn hold_disables_unexpired_grant_and_survives_restart() {
        crate::testenv::with_temp_data_dir("claude-hold", || {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                let path = format!("{}/hold.db", crate::state::data_dir());
                let store = LocalStore::open(&path).await.unwrap();
                let tool = account(&store).await;
                let reference = keychain::refresh_ref("claude", "test");
                keychain::set(&reference, "held").unwrap();
                store
                    .set_setting(&publisher::exp_key("claude", "test"), "9999999999")
                    .await
                    .unwrap();
                let fake = Fake::default();
                refresh(&store, &tool, &fake, "held", 1).await.unwrap();
                drop(store);
                let store = LocalStore::open(&path).await.unwrap();
                assert!(on_hold(&store, &tool).await.unwrap());
                assert!(!may_poll(&store, &tool, 600).await);
                refresh(&store, &tool, &fake, "held", 600).await.unwrap();
                assert_eq!(fake.0.load(Ordering::Relaxed), 1);
                keychain::set(&reference, "new").unwrap();
                assert!(!on_hold(&store, &tool).await.unwrap());
                assert!(!store.list_tools().await.unwrap()[0].sell_enabled);
            });
        });
    }

    #[test]
    fn rejected_grant_survives_concurrency_restart_and_aliases() {
        crate::testenv::with_temp_data_dir("refresh-test", || {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                let path = format!("{}/test.db", crate::state::data_dir());
                let store = LocalStore::open(&path).await.unwrap();
                let mut tool = account(&store).await;
                let reference = keychain::refresh_ref("claude", "test");
                keychain::set(&reference, "expired").unwrap();
                let fake = Fake::default();
                let request = || refresh(&store, &tool, &fake, "expired", 1);
                let (a, b) = tokio::join!(request(), request());
                assert!(a.unwrap().is_none() && b.unwrap().is_none());
                drop(store);
                let store = LocalStore::open(&path).await.unwrap();
                assert!(blocked(&store, &tool).await.unwrap());
                let pool = std::sync::Mutex::new(asale_client_core::AccountPool::new(
                    asale_client_core::Strategy::FillFirst,
                ));
                publisher::rebuild_pool(&store, &pool).await;
                assert_eq!(pool.lock().unwrap().statuses(600)[0].status, "expired");
                assert!(!may_poll(&store, &tool, 600).await);
                tool.provider = "claude_work".into();
                refresh(&store, &tool, &fake, "expired", 86400)
                    .await
                    .unwrap();
                assert_eq!(fake.0.load(Ordering::Relaxed), 1);
                tool.provider = "claude".into();
                keychain::set(&reference, "new").unwrap();
                assert!(
                    !keychain::replace_login("claude", "test", Some("expired"), "stale", None)
                        .unwrap()
                );
                assert!(!blocked(&store, &tool).await.unwrap());
                assert!(refresh(&store, &tool, &fake, "new", 86401)
                    .await
                    .unwrap()
                    .is_some());
                assert_eq!(
                    keychain::get(&reference).unwrap().as_deref(),
                    Some("rotated")
                );
                refresh(&store, &tool, &fake, "new", 86402).await.unwrap();
                assert_eq!(fake.0.load(Ordering::Relaxed), 2);
            });
        });
    }

    #[tokio::test]
    async fn disabled_and_imported_accounts_never_refresh() {
        let store = LocalStore::open_memory().await.unwrap();
        let mut tool = account(&store).await;
        let fake = Fake::default();
        tool.sell_enabled = false;
        assert!(!may_poll(&store, &tool, 1).await);
        refresh(&store, &tool, &fake, "expired", 1).await.unwrap();
        tool.sell_enabled = true;
        tool.origin = Some("import".into());
        store
            .set_setting(&publisher::exp_key("claude", "test"), "10")
            .await
            .unwrap();
        assert!(may_poll(&store, &tool, 9).await);
        assert!(!may_poll(&store, &tool, 10).await);
        refresh(&store, &tool, &fake, "expired", 11).await.unwrap();
        assert_eq!(fake.0.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn rate_limit_is_bounded_and_unknown_outcomes_never_replay() {
        let store = LocalStore::open_memory().await.unwrap();
        let tool = account(&store).await;
        let fake = Fake::default();
        for now in [0, 60, 899, 900, 1799, 1800, 3600, 7200] {
            refresh(&store, &tool, &fake, "busy", now).await.unwrap();
        }
        assert_eq!(fake.0.load(Ordering::Relaxed), 3);
        store
            .set_setting(&grant_key("interrupted"), "pending")
            .await
            .unwrap();
        for token in ["interrupted", "broken", "broken"] {
            refresh(&store, &tool, &fake, token, 8000).await.unwrap();
        }
        assert_eq!(fake.0.load(Ordering::Relaxed), 4);
        let err = fake.refresh("broken").await.unwrap_err();
        assert!(!err.to_string().contains("redact-me"));
        assert!(matches!(
            err.downcast_ref(),
            Some(ClaudeRefreshError::Unknown)
        ));
        let err = fake.refresh("expired").await.unwrap_err();
        assert!(matches!(
            err.downcast_ref(),
            Some(ClaudeRefreshError::Rejected)
        ));
    }
}
