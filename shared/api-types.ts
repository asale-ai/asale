// Shapes the asale server returns, shared by both frontends.
//
// The desktop client (`asale-client`, Vite + React 18) and the web console
// (`asale-web`, Next.js + React 19) each used to declare these independently,
// and they had already drifted apart while describing the very same JSON:
//
//   - `region` was `string | null` in one and `string` in the other,
//   - `role` existed only in the web copy, so the client could not read it,
//   - `created_at` was `string` in one and `string | number` in the other,
//   - `OAuthAccount.provider` was a bare `string` in one, a union in the other.
//
// Only one of each pair could be right. These declarations are checked against
// the handlers that produce them (`api/profile.rs`, `api/market.rs`) — see the
// per-field notes where a frontend's old guess was wrong.
//
// Types only: everything here is erased at build time, so neither bundler ever
// resolves this file — it costs nothing at runtime and needs no package
// manager workspace. Runtime code stays in each app; the two use different
// i18n libraries, React majors and styling systems, so components are not
// shareable without a real design-system effort.

/** Platform identity providers. */
export type OAuthProvider = "google" | "github";

export interface OAuthAccount {
  provider: OAuthProvider;
  email: string;
}

/** `GET /api/v1/me/profile`. */
export interface Profile {
  user_id: number;
  email: string;
  /** `users.name`, a non-null column — empty string when never set, not null. */
  name: string;
  /** `users.avatar_url`, likewise non-null and possibly empty. */
  avatar_url: string;
  /** `users.region`, likewise non-null and possibly empty. */
  region: string;
  kyc_level: number;
  status: number;
  /** `user` | `admin` — gates the admin center link. */
  role: string;
  /** ISO-8601 UTC, formatted server-side (`YYYY-MM-DDTHH:MM:SSZ`). */
  created_at: string;
  has_password: boolean;
  oauth_accounts: OAuthAccount[];
}

/** One token class's pricing for a model. Amounts are micro-USDT per 1k tokens. */
export interface MarketModelPrice {
  /** `input` | `output` | `cache_read` | `cache_write`. */
  token_type: string;
  ref_price: number;
  market_price: number;
  discount: number;
}

/** One entry of [`MarketModel.video_tiers`]: a rate, and what a request must
 *  say for it to apply. */
export interface VideoTier {
  /** Multiple of the row's own per-second price. */
  mult: number;
  /** `true`/`false` where the rate depends on a soundtrack, else `null`. */
  audio?: boolean | null;
  /** `"720p"`, `"4k"`, … where the rate is a resolution tier, else `null`. */
  res?: string | null;
  /** `"i2v"`, `"t2v"`, … where the rate is for one request shape. */
  mode?: string | null;
}

/** One entry of [`MarketModel.params`]: what a model accepts for one field. */
export type ModelParam =
  | { type: "enum"; values: (string | number)[] }
  | { type: "range"; min?: number; max?: number }
  | { type: "boolean" };

/** One row of `GET /api/v1/market/models`. */
export interface MarketModel {
  /** Bare model id, as it appears in a request body. */
  model: string;
  /** Catalog id, `vendor/model` (the platform stores the two halves apart). */
  model_id: string;
  provider: string;
  display_name: string;
  context_length: number;
  modality: string;
  /** Ceiling on what one answer may contain, `0` when the vendor states none.
   *  The model page's request example is bounded by it. */
  max_completion_tokens?: number;
  /** The request fields this model accepts (`temperature`, `tools`, …). Empty
   *  where the vendor publishes no list, which reads as "no opinion" — the
   *  page then offers the whole template rather than nothing. */
  supported_parameters?: string[];
  /** What this row's prices are *per*: `token` for chat and image models,
   *  `second` for video and transcription, `character` for speech. The board
   *  shows one price column for every modality, so the unit travels with the
   *  row rather than living in the heading. Absent from an older server, which
   *  reads as `token` — what every row was before the media market existed. */
  billing_unit?: "token" | "second" | "character";
  /** What this model accepts beyond its endpoint's always-fields, as one
   *  descriptor map: `{"aspect_ratio": {"type":"enum","values":["1:1"]},
   *  "n": {"type":"range","min":1,"max":6}, "seed": {"type":"boolean"}}`.
   *
   *  Normalised on the server from the two endpoints that publish it, so a
   *  reader never has to know which one a row came from. Empty means the
   *  vendor published none — "no opinion", not "nothing", so a page falls back
   *  to its modality's template rather than showing an empty form. */
  params?: Record<string, ModelParam>;
  /** The dearer per-second rates a video model sells, as multiples of the
   *  price beside them: `veo-3.1` is one price silent, twice it with audio and
   *  three times it in 4K with audio. A `null` qualifier is one the rate does
   *  not depend on, so it applies to any request; the dearest rung a request
   *  matches is the one it is billed at (`gateway::media`). Empty — every
   *  non-video row and half the video ones — means one price. */
  video_tiers?: VideoTier[];
  /** Voices a speech model answers to. Required on `/audio/speech`, and no
   *  two vendors agree on a name — empty means the vendor published none, so a
   *  caller has to look it up rather than be shown a guess. */
  supported_voices?: string[];
  /** What the model produces (`["image"]`, `["video"]`, `["speech"]`,
   *  `["transcription"]`). Empty or absent is text, which is what every row
   *  meant before the non-text market existed — never "unknown".
   *
   *  This is what decides which endpoint buys the model and which credential
   *  families may sell it; `modality` above is the vendor's prose form of the
   *  same fact (`"text+image->video"`) and is what the board renders. */
  output_modalities?: string[];
  prices: MarketModelPrice[];
  /** Buyer fee added to the base price, in basis points. */
  buyer_fee_bp?: number;
  /** Cheapest available lane’s base price, in whole percent of list. */
  offer_pct?: number | null;
  /** Market price as a fraction of the vendor's list price, in [0.1, 1.0]. */
  ratio: number;
  /** `1 - ratio`, i.e. how far below list the model is trading. */
  discount: number;
  supply_capacity_tokens: number;
  /** Online sell-side subscriptions offering this model right now. */
  online_lanes: number;
  /** Buy-side calls in the last complete minute. */
  calls_last_minute: number;
  /** Alias of `calls_last_minute`, kept for older clients. */
  demand: number;
  /**
   * How much of this model's live supply has proved it serves this model.
   *
   * A pair, not a boolean, and both `null` when the platform has no reading —
   * a model with no supply, or a deployment with verification switched off.
   * "3 of 5 checked" is something a buyer can weigh; a green tick over a
   * market where one lane in five passed would be a claim the platform cannot
   * support, and a red one would accuse sellers nobody has got to yet.
   *
   * Aggregate by design. Which *lanes* failed is not on a public endpoint:
   * that list is a directory of who is under suspicion, and it is nobody's
   * business but the seller's and the operator's.
   */
  verified_lanes: number | null;
  declared_lanes: number | null;
}

/**
 * Third-party scores for one model, from Artificial Analysis
 * (`asale-server/src/benchmarks.rs`).
 *
 * Every field is nullable and means it: AA does not run every evaluation
 * against every model, and it only measures serving performance for models it
 * currently probes. `null` is "not measured" and must be excluded from a
 * ranking rather than sorted to the bottom of one — a model with no coding
 * score is not the worst coder.
 */
export interface ModelBenchmark {
  /** AA's own slug for the entry this model was matched to, and its name
   *  there. Shown so a reader can check the pairing — AA benchmarks each
   *  reasoning effort separately and the sync picks one. */
  aa_slug: string;
  aa_name: string;
  /** Composite indices, 0-100. */
  intelligence: number | null;
  coding: number | null;
  math: number | null;
  /** Individual evaluations, 0-1 fractions. */
  mmlu_pro: number | null;
  gpqa: number | null;
  hle: number | null;
  livecodebench: number | null;
  scicode: number | null;
  aime: number | null;
  /** Median throughput, output tokens per second. */
  output_tps: number | null;
  /** Median time to first token, seconds. */
  ttft_seconds: number | null;
  /** The vendor's list price as AA measured it — **USD per 1M tokens**, not
   *  the platform's micro-USDT per 1k. The two units are deliberately not
   *  reconciled server-side so it stays obvious which side of a
   *  "cheaper than list" comparison came from where. */
  aa_price_input: number | null;
  aa_price_output: number | null;
  aa_price_blended: number | null;
}

/** One row of `GET /api/v1/market/rankings`: a tradable model, its live market
 *  price, and its scores if it has any. */
export interface RankingModel {
  model: string;
  model_id: string;
  provider: string;
  display_name: string;
  context_length: number;
  /** Market price as a fraction of list price, in [0.1, 1.0]. */
  ratio: number;
  /** `1 - ratio`. */
  discount: number;
  /** Micro-USDT per 1k tokens. */
  market_input: number;
  market_output: number;
  ref_input: number;
  ref_output: number;
  supply_capacity_tokens: number;
  online_lanes: number;
  /** Buy-side calls over the last 24 hours; the leaderboard's demand figure. */
  calls_last_24h: number;
  /** Absent for models Artificial Analysis does not score — image, audio,
   *  search and deep-research variants, mostly. */
  bench: ModelBenchmark | null;
}

/** Response of `GET /api/v1/market/rankings`. */
export interface RankingsResp {
  models: RankingModel[];
  /** When the scores were last pulled, unix seconds; 0 if never. */
  benchmarks_updated_ts: number;
  /** Credit the benchmark source requires wherever its data is shown. It
   *  travels with the data so a UI cannot quietly drop it. */
  attribution: { name: string; url: string };
}

/** One point on a model's price chart. */
export interface PricePoint {
  /** Bucket start, unix seconds. */
  ts: number;
  /** Mean ratio over the bucket (equal to the ratio itself for minutes). */
  ratio: number;
  ratio_min: number;
  ratio_max: number;
  /** Mean online subscriptions over the bucket. */
  lanes: number;
  /** Total calls in the bucket. */
  calls: number;
  ref_input: number;
  ref_output: number;
}

/** Chart granularities `GET /api/v1/market/price-history` accepts. */
export type PriceGranularity = "minute" | "hour" | "day" | "month";

/** One country on the world map (`GET /api/v1/market/globe`, `regions`).
 *
 *  Country-level only: the endpoint aggregates `users.region` and never
 *  identifies an account. `"ZZ"` is every user who declared no country. */
export interface GlobeRegion {
  /** ISO 3166-1 alpha-2, or `ZZ` for "not set". */
  region: string;
  users: number;
  providers: number;
  consumers: number;
  tokens: number;
  amount_usdt: number;
  tasks: number;
}

/** Tokens that moved from a seller's country to a buyer's country. */
export interface GlobeFlow {
  from: string;
  to: string;
  tokens: number;
  tasks: number;
  amount_usdt: number;
}

/** Response of `GET /api/v1/market/globe`. */
export interface Globe {
  minutes: number;
  regions: GlobeRegion[];
  flows: GlobeFlow[];
}

/** How far a scan-to-pay session has got (server: `session_status_name`).
 *
 *  `matched` means a transfer was seen on chain; `credited` means it also
 *  cleared confirmations and reached the balance. They are distinct because a
 *  user watching the sheet wants to know the money arrived several minutes
 *  before it is spendable. */
export type DepositSessionStatus = "pending" | "matched" | "credited" | "expired";

/** The transfer a session caught, once one lands. */
export interface DepositSessionTx {
  tx_hash: string;
  /** What actually arrived — an exchange takes its own fee out of the figure
   *  the user typed, so this rarely equals the session's `amount`. */
  amount: number | null;
  confirmations: number | null;
  credited: boolean;
  /** What was actually charged, micro-USDT — meaningful once `credited`.
   *  Absent on servers older than 2026-09-08. */
  fee?: number | null;
  /** Tax held apart from the fee. Absent on servers that predate it. */
  tax?: number | null;
}

/** `POST /api/v1/wallet/deposit-session` and
 *  `GET /api/v1/wallet/deposit-session/:ref`.
 *
 *  A session is a view object: it tracks one top-up so the page can announce
 *  the arrival itself. It holds no funds — the same deposit is credited
 *  identically with no session at all. */
export interface DepositSession {
  ref: string;
  chain: string;
  address: string;
  /** Requested micro-USDT, or null for "any amount". */
  amount: number | null;
  /** Wallet-ready payment request (Solana Pay). Null on rails with no scheme
   *  worth scanning — TRON — where the bare address is the better QR. */
  pay_uri: string | null;
  status: DepositSessionStatus;
  created_ts: number;
  expires_ts: number;
  deposit: DepositSessionTx | null;
}

/** Response of `GET /api/v1/market/price-history`. */
export interface PriceHistory {
  model: string;
  model_id: string;
  display_name: string;
  granularity: string;
  ratio: number;
  discount: number;
  ref_prices: { input: number; output: number; cache_read: number; cache_write: number };
  market_prices: { input: number; output: number; cache_read: number; cache_write: number };
  points: PricePoint[];
}

/** One point of a featured model's sparkline — `ts` and `ratio`, nothing else.
 *
 *  Deliberately not a `PricePoint`: the ticker draws a single line in ~120px,
 *  so the six other fields would be bytes on the wire for pixels nobody renders.
 */
export interface SparkPoint {
  /** Bucket start, unix seconds. */
  ts: number;
  ratio: number;
}

/** One card of `GET /api/v1/market/featured`. */
export interface FeaturedModel {
  model: string;
  model_id: string;
  provider: string;
  display_name: string;
  /** Buyer fee added to the base price, in basis points. */
  buyer_fee_bp?: number;
  /** Cheapest available lane’s base price, in whole percent of list. */
  offer_pct?: number | null;
  /** Market price as a fraction of list price, in [0.1, 1.0]. */
  ratio: number;
  /** `1 - ratio`. */
  discount: number;
  /**
   * Change in `ratio` over the last 24h, as a signed fraction (0.05 = +5%).
   *
   * `null` when the model has no history to compare against — a model priced
   * for the first time has no 24h change, and rendering that as `0.00%` would
   * claim a measurement that was never made.
   */
  change_24h: number | null;
  /** Micro-USDT per 1k tokens, at the current ratio. */
  market_prices: { input: number; output: number };
  /** The vendor's list price, same units. */
  ref_prices: { input: number; output: number };
  /** Oldest first, ready to draw. Empty for a model with no history yet. */
  points: SparkPoint[];
}

/** Response of `GET /api/v1/market/featured`. */
export interface FeaturedResp {
  models: FeaturedModel[];
  /** The bucket size of every `points` array — currently always `"hour"`. */
  granularity: PriceGranularity;
}

/** One row of `GET /api/v1/admin/settings`. */
export interface AppSetting {
  key: string;
  value: unknown;
  updated_ts: number;
  updated_by: number | null;
}

// ── API keys ────────────────────────────────────────────────────────

/**
 * One row of `GET /api/v1/apikeys` (`asale-server/src/api/apikeys.rs`).
 *
 * The key itself is never in here. `key_preview` is the masked form the list
 * shows; the plaintext comes back only from `POST /apikeys` (once, at creation)
 * and from `POST /apikeys/:id/reveal`.
 */
export interface ApiKeyRow {
  id: number;
  /** The owner-chosen name. May be empty. */
  label: string;
  /** e.g. `sk-asale-E1T3••••nwo4` — the tail is what tells two keys apart.
   *
   *  Keys minted before the server stored previews have no recoverable
   *  plaintext, so those read `sk-asale-••••••••`: all shape, no tail. They are
   *  exactly the rows with `revealable: false`, which is the signal to explain
   *  the bullets rather than let them look like a rendering bug. */
  key_preview: string;
  /** This row is the key *this machine's* proxy and CLIs are holding. Always
   *  false on the web console, which has no local key to compare against. */
  held?: boolean;
  /** Raw column: 1 active, 2 disabled. Prefer `enabled`. */
  status: number;
  /** The owner-facing on/off switch. */
  enabled: boolean;
  /** The key the desktop app hands to the tools it buys through. */
  is_default: boolean;
  /** RFC 3339, or null for "never expires". */
  expires_at: string | null;
  /** Computed server-side against the server clock, not the browser's. */
  expired: boolean;
  /** `enabled && !expired` — what actually authenticates. */
  usable: boolean;
  created_at: string;
  /** False for keys minted before the sealed copy existed: those cannot be
   *  shown again, only replaced. */
  revealable: boolean;
  /** The highest market price this key buys at, in whole percent of the
   *  vendor's list price. 100 = list price = no ceiling, which is what the
   *  market itself is capped at. Requests above it are refused
   *  (`price_above_cap`) instead of being served at a price nobody agreed to. */
  max_ratio_pct: number;
  /** Micro-USDT this key may spend per window, or null for no ceiling — which
   *  is the ordinary case: the key then spends against the account balance and
   *  nothing narrower. */
  budget_usdt: number | null;
  /** Micro-USDT spent in the *current* window. Reported as 0 once the window
   *  has ended, so a daily ceiling reads empty the next morning rather than
   *  still full. */
  spent_usdt: number;
  /** How often the ceiling resets: `""` = never (one ceiling for the life of
   *  the key), otherwise `day`, `week` or `month` — UTC midnight, Monday, the
   *  1st. */
  budget_period: "" | "day" | "week" | "month";
  /** RFC 3339 instant the current window ends, or null when there is none. */
  budget_reset_at: string | null;
}

/** `GET /api/v1/apikeys`. */
export interface ApiKeyList {
  keys: ApiKeyRow[];
  /** How many keys one account may hold, so the UI can say so before the 409. */
  max_keys: number;
  /** This account is not actually held to `max_keys` (administrators). Stated
   *  rather than folded into the number, so a console never shows an exempt
   *  account "12 / 10" beside a button it has disabled for no reason. */
  unlimited: boolean;
  /** What "no price ceiling" is spelled as, and the lowest ceiling worth
   *  setting — stated by the server so no frontend hard-codes the range. */
  max_ratio_pct_default: number;
  max_ratio_pct_min: number;
}

/** `POST /api/v1/apikeys` — the one moment the plaintext is returned. */
export interface ApiKeyCreated {
  id: number;
  key: string;
  label: string;
  key_preview: string;
  is_default: boolean;
  expires_at: string | null;
  /** The ceiling this key was minted with, in whole percent of list price. */
  max_ratio_pct: number;
  /** The spend ceiling it was minted with, and how often it resets. */
  budget_usdt: number | null;
  budget_period: string;
}

/** `PATCH /api/v1/apikeys/:id`. */
export interface ApiKeyUpdated {
  key: ApiKeyRow;
  /** The default moved onto this key. Whatever tools are buying through this
   *  account are now holding the wrong credential — the desktop client offers
   *  to rewrite them, the web console can only say so. */
  default_moved: boolean;
}

// ── errors ──────────────────────────────────────────────────────────

/**
 * The body of every non-2xx REST response (`asale-server/src/error.rs`).
 *
 * `message` is English. It exists so a curl user and an untranslated build see
 * something readable, but it is **not** what a UI should render: `key` names an
 * entry in the frontend's own message catalog and `params` carries the values
 * that entry interpolates, so the user reads the failure in their language. Use
 * the shared helpers (`errorText` in each app) rather than reaching for
 * `message` directly.
 *
 * `key` is absent for messages with no catalog entry — internal invariants and
 * upstream provider text, which fall back to `message`.
 */
export interface ApiErrorBody {
  message: string;
  /** Coarse machine tag: `unauthorized`, `payment_required`, … Branch on this. */
  code: string;
  /** Catalog key, e.g. `errors.wallet.insufficientBalance`. */
  key?: string;
  /** Interpolation values named by the catalog entry. */
  params?: Record<string, string | number | boolean>;
}

export interface ApiErrorEnvelope {
  error: ApiErrorBody;
}
