import type { AccountStatus } from "./lib";

const statusKeys: Record<AccountStatus["status"], string> = {
  available: "publish.statusAvailable",
  cooldown: "publish.statusCooldown",
  expired: "publish.statusExpired",
  exhausted: "publish.statusExhausted",
  suspended: "publish.statusAntigravitySuspended",
  verification: "publish.statusVerification",
  proxy_error: "publish.statusProxyError",
  partial: "publish.statusPartial",
  unavailable: "publish.statusUnavailable",
  withheld: "publish.statusWithheld",
};

export function accountStatusKey(status: AccountStatus["status"]) {
  return statusKeys[status] ?? "publish.statusUnknown";
}

export function canSell(a: AccountStatus) {
  return a.sell_enabled && !a.login_expired && !a.claude_account_on_hold &&
    (a.status === "available" || a.status === "partial");
}

/** An explicit empty list means the provider supplied no current account window.
 * Older daemons may supply only a single, possibly zero, reading. */
export function providerWindows(a: AccountStatus) {
  if (a.key_based) return [];
  if (a.account_windows != null) return a.account_windows;
  if (a.window_used_percent == null) return [];
  return [{
    key: a.window_key ?? "",
    label: a.window_key ?? "",
    used_percent: a.window_used_percent,
    reset_at: a.window_reset_at,
  }];
}
