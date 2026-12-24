//! Grok (xAI) の使用量取得。
//!
//! grok CLI は `~/.grok/auth.json` に OAuth 認証情報 (access_token / refresh_token /
//! oidc_issuer / oidc_client_id) を保存する。Chrome の Cookie ではないため
//! `[grok]` config は Antigravity と同じく top-level(profile とは独立)。
//!
//!   GET https://cli-chat-proxy.grok.com/v1/user?include=subscription
//!     -> { email, subscriptionTier, hasGrokCodeAccess, ... }
//!   GET https://cli-chat-proxy.grok.com/v1/billing?format=credits
//!     -> { config: { creditUsagePercent?, currentPeriod: { type, end }, ... } }
//!
//! access token が期限切れなら `POST https://auth.x.ai/oauth2/token`
//! (grant_type=refresh_token, client_id=<auth.json.oidc_client_id>) で更新する。
//! grok CLI は public OAuth client のため client_secret は不要。

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde_json::Value;
use wreq::{Client, StatusCode};

use crate::config::GrokCfg;
use crate::http::{
    get_json, is_retryable_status, no_retry_after_refresh, post_form, retryable_error,
};
use crate::model::{LimitObservation, Usage, UsageRow, Window, WindowKind};

/// CLI が読み書きする通信先。debug ログでも公開されているので固定で埋めてよい。
const CHAT_PROXY: &str = "https://cli-chat-proxy.grok.com/v1";
/// OAuth issuer(auth.x.ai)の token endpoint。`/.well-known/openid-configuration`
/// にも同じ値がある。issuer が別の deployment に切り替わる可能性は低いが、
/// auth.json 側の `oidc_issuer` を優先して読む。
const DEFAULT_TOKEN_URL: &str = "https://auth.x.ai/oauth2/token";

/// エンドポイント叩き分けを 1 経路にまとめた対外向け API。
pub async fn fetch(client: &Client, cfg: Option<&GrokCfg>) -> Result<Vec<UsageRow>> {
    let path = auth_path(cfg).context("no Grok auth.json found (grok CLI not signed in?)")?;
    let mut auth =
        load_auth(&path).with_context(|| format!("reading Grok auth file {}", path.display()))?;

    // 1 回の fetch で refresh は 1 度だけ(pixellab.rs と同じ制約)。xAI も Supabase と同じく
    // refresh token を rotation するが、ai-usage は auth.json を書き戻さない読み取り専用
    // ツールなので、2 回撃つとディスク上の token が現行の 2 世代前になる。直前に発行された
    // ばかりの access token が 401 を返す状況は revoke 等であり、refresh では回復しない。
    let mut refreshed = false;
    if auth.expires_in() < 60 {
        auth = refresh(client, &auth)
            .await
            .map_err(no_retry_after_refresh)
            .context("refreshing Grok OAuth token")?;
        refreshed = true;
    }

    let user = match get_user(client, &auth.access).await {
        Ok(v) => v,
        Err(e) if is_auth_error(&e) && !refreshed => {
            auth = refresh(client, &auth)
                .await
                .map_err(no_retry_after_refresh)
                .context("refreshing after unauthorized user response")?;
            get_user(client, &auth.access)
                .await
                .map_err(no_retry_after_refresh)?
        }
        // refresh 済みの経路で出た失敗は、外側の backoff 再試行に回さない。job ごと
        // やり直すと auth.json を読み直して同じ(古い)refresh token を再送してしまう。
        Err(e) if refreshed => return Err(no_retry_after_refresh(e)),
        Err(e) => return Err(e),
    };
    // credits は請求上の monthlyLimit/used と異なり、利用枠の実際の周期を返す。
    // 使用率が省略されることもあるが、その場合は 0% と推測せず不明として残す
    // (Free と確定していれば窓自体を作らない。build_usage を参照)。
    // 401/403 なら auth 側の問題なので surface する。
    let billing = match get_billing(client, &auth.access).await {
        Ok(v) => Some(v),
        Err(e) if is_auth_error(&e) => return Err(e),
        Err(_) => None,
    };

    let mut usage = build_usage(&user, billing.as_ref());
    usage.limit_observation = read_limit_observation(&path, Utc::now());
    Ok(UsageRow::single(usage))
}

/// 認証情報がある = Grok を表示可能。Antigravity と同じく、`enabled = false` の
/// 明示指定を最優先する。
pub fn available(cfg: Option<&GrokCfg>) -> bool {
    if matches!(cfg, Some(c) if c.enabled == Some(false)) {
        return false;
    }
    auth_path(cfg).map(|p| p.exists()).unwrap_or(false)
}

// ================================ REST エンドポイント ================================

async fn get_user(client: &Client, access: &str) -> Result<Value> {
    // `?include=subscription` を渡すと `subscriptionTier` が入る。
    // Free アカウントでは null が返る。
    get_json(
        client,
        &format!("{CHAT_PROXY}/user?include=subscription"),
        "",
        Some(access),
        None,
    )
    .await
    .context("fetching /v1/user")
}

async fn get_billing(client: &Client, access: &str) -> Result<Value> {
    let url = format!("{CHAT_PROXY}/billing?format=credits");
    let response = client
        .get(&url)
        .header("Authorization", format!("Bearer {access}"))
        .header("x-xai-token-auth", "xai-grok-cli")
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|error| retryable_error(format!("GET {url}: {error}")))?;
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|error| retryable_error(format!("reading GET response from {url}: {error}")))?;
    if !status.is_success() {
        if body.contains("Just a moment") || body.to_ascii_lowercase().contains("cloudflare") {
            return Err(retryable_error(format!(
                "Cloudflare challenge (HTTP {}). Open the site to refresh its session, then retry.",
                status.as_u16()
            )));
        }
        let message = format!(
            "HTTP {} from {url}: {}",
            status.as_u16(),
            body.chars().take(160).collect::<String>()
        );
        return Err(if is_retryable_status(status) {
            retryable_error(message)
        } else {
            anyhow::anyhow!(message)
        });
    }
    serde_json::from_str(&body).context("parsing Grok credits billing response")
}

/// token refresh で回復し得る auth 失敗(401 / 403)を detect する。
///
/// retryable marker が付いたエラーは対象外。`cli-chat-proxy.grok.com` は Cloudflare
/// 前面で、しかも Chrome エミュレーションなしの plain client で叩くため challenge を
/// 踏み得る。その文言 "Cloudflare challenge (HTTP 403)..." を auth 失敗と誤認すると、
/// 無駄な refresh の末に "Re-run `grok login`" という誤った案内が出たうえ、
/// retryable marker が失われて backoff 再試行も行われなくなる。
fn is_auth_error(err: &anyhow::Error) -> bool {
    if crate::http::is_retryable(err) {
        return false;
    }
    let msg = format!("{err:#}");
    msg.contains("HTTP 401") || msg.contains("HTTP 403")
}

// ================================ 使用量の構築 =================================

/// `/v1/user` と optional `/v1/billing` を Usage に畳み込む。
///
/// - plan = `subscriptionTier`(null または欠落時は "Free")。
/// - long = credits の現行周期と、明示された使用率。使用率が無ければ不明。
///   ただし Free と確定していて使用率が無いときは作らない(下記)。
/// - short = None(grok CLI は短期 window を REST では露出していない)。
fn build_usage(user: &Value, billing: Option<&Value>) -> Usage {
    let email = user
        .get("email")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let plan = plan_label(user);
    // Free の credits 応答は週次の期間だけを返し、使用率を含まない。Free で実際に効くのは
    // モデル別のローリング24時間枠で、この期間の終わりに回復するとは確かめられていない。
    // 期間だけの窓は常に空のバーになり、終わりの時刻も「待てば戻る」リセットに見えるので作らない。
    // Free の確定は明示の null だけで行い、欠落は不明として窓を残す。明示の 0% も残す。
    let free_confirmed = matches!(user.get("subscriptionTier"), Some(Value::Null));
    let long = billing
        .and_then(billing_to_window)
        .filter(|window| !(free_confirmed && window.used_percent.is_none()));

    Usage {
        email,
        plan,
        long,
        ..Usage::default()
    }
}

fn plan_label(user: &Value) -> Option<String> {
    let tier = user
        .get("subscriptionTier")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    match tier {
        Some(t) => Some(t.to_string()),
        None => Some("Free".to_string()),
    }
}

fn billing_to_window(v: &Value) -> Option<Window> {
    let config = v.get("config").unwrap_or(v);
    let period = config.get("currentPeriod")?;
    let kind = match period.get("type")?.as_str()? {
        "USAGE_PERIOD_TYPE_WEEKLY" => WindowKind::Weekly,
        "USAGE_PERIOD_TYPE_MONTHLY" => WindowKind::Monthly,
        _ => return None,
    };
    let used_percent = number_val(config.get("creditUsagePercent"))
        .filter(|percent| percent.is_finite() && *percent >= 0.0)
        .map(|percent| percent.min(100.0));
    let resets_at = period
        .get("end")
        .or_else(|| config.get("billingPeriodEnd"))
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&Utc));
    Some(Window {
        kind,
        used_percent,
        resets_at,
    })
}

fn number_val(v: Option<&Value>) -> Option<f64> {
    let v = v?;
    // `{val: N}` の nested と、そのままの N の両方に対応する。
    v.get("val").and_then(Value::as_f64).or_else(|| v.as_f64())
}

/// Grok Build の直近の拒否応答を読む。週次 credits API に含まれない Free の
/// モデル別24時間枠であり、会話を送信せず確認できる唯一の手元の観測値。
/// 成功ログにはモデル名が無いため、別モデルの成功で拒否記録を消さない。
///
/// これは過去の出来事の記録で、現在の使用率でも回復時刻でもない。拒否の `actual` は
/// ライブの値ではない (実測: 21時間あいた拒否のあいだに成功が3件あっても 615636 のまま
/// 変わらず、手元の成功ログのトークン数の合計とも一致しない)。表示側は「使用率は不明」と
/// 「何時に拒否されたか」に分けて描き、使用率・リセット・回復見込みに変換しない。
fn read_limit_observation(auth_path: &Path, now: DateTime<Utc>) -> Option<LimitObservation> {
    const TAIL_BYTES: u64 = 1_048_576;
    let log_path = auth_path.parent()?.join("logs/unified.jsonl");
    let mut file = std::fs::File::open(log_path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let text = if start > 0 {
        text.split_once('\n')?.1
    } else {
        &text
    };
    parse_recent_limit_observation(text, now)
}

fn parse_recent_limit_observation(log: &str, now: DateTime<Utc>) -> Option<LimitObservation> {
    for line in log.lines().rev() {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(observed_at) = event
            .get("ts")
            .and_then(Value::as_str)
            .and_then(|time| DateTime::parse_from_rfc3339(time).ok())
            .map(|time| time.with_timezone(&Utc))
        else {
            continue;
        };
        let age = now - observed_at;
        if age < chrono::Duration::zero() {
            continue;
        }
        if age > chrono::Duration::hours(24) {
            break;
        }
        if event.get("msg").and_then(Value::as_str) == Some("shell.turn.inference_failed")
            && let Some(observation) = parse_limit_event(&event, observed_at)
        {
            return Some(observation);
        }
    }
    None
}

fn parse_limit_event(event: &Value, observed_at: DateTime<Utc>) -> Option<LimitObservation> {
    let ctx = event.get("ctx")?;
    if !matches!(ctx.get("kind")?.as_str()?, "rate_limit" | "rate_limited") {
        return None;
    }
    let message = ctx.get("message")?.as_str()?;
    if !message.contains("subscription:free-usage-exhausted") {
        return None;
    }
    let model = message
        .split_once("for model ")?
        .1
        .split_whitespace()
        .next()?
        .trim_end_matches(['.', ','])
        .to_string();
    let numbers = message
        .split_once("tokens (actual/limit): ")?
        .1
        .split_once('/')?;
    let used_tokens = numbers.0.parse::<u64>().ok()?;
    let limit_tokens = numbers
        .1
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse::<u64>()
        .ok()?;
    if limit_tokens == 0 || model.is_empty() {
        return None;
    }
    Some(LimitObservation {
        model,
        observed_at,
        used_tokens,
        limit_tokens,
    })
}

// ================================ 認証情報の読み込みと更新 ================================

#[derive(Clone)]
struct Auth {
    access: String,
    refresh: String,
    /// Unix 秒。未知の場合は 0。
    expiry: i64,
    /// refresh 先の token endpoint。auth.json の oidc_issuer から組み立てる。
    token_url: String,
    /// refresh 時の client_id。auth.json の oidc_client_id 相当。
    client_id: String,
}

impl Auth {
    fn expires_in(&self) -> i64 {
        if self.expiry == 0 {
            return 0;
        }
        self.expiry.saturating_sub(Utc::now().timestamp())
    }
}

pub(crate) fn auth_path(cfg: Option<&GrokCfg>) -> Option<PathBuf> {
    if let Some(p) = cfg.and_then(|c| c.auth_path.as_ref()) {
        return Some(crate::config::expand_home(p));
    }
    dirs::home_dir().map(|h| h.join(".grok").join("auth.json"))
}

fn load_auth(path: &Path) -> Result<Auth> {
    let data = std::fs::read_to_string(path)?;
    parse_auth_document(&data)
}

/// `~/.grok/auth.json` の JSON 文字列を `Auth` に変換する。file I/O とは分離し、
/// unit test で tempfile なしで parse 分岐(動的キー wrapper / flat / 複数 entry)を
/// 網羅できるようにしてある。
fn parse_auth_document(data: &str) -> Result<Auth> {
    let v: Value = serde_json::from_str(data)?;
    // トップレベルは動的キー(`"<issuer>::<client_id>": {...}`)。最も新しい `create_time`
    // の entry を採用する。key を持たなければ file 全体を entry として扱う互換 fallback。
    let entry = select_entry(&v).context("Grok auth.json has no usable entry")?;

    let access = entry
        .get("key")
        .and_then(Value::as_str)
        .context("auth entry has no `key` (access token)")?
        .to_string();
    let refresh = entry
        .get("refresh_token")
        .and_then(Value::as_str)
        .context("auth entry has no `refresh_token`")?
        .to_string();
    let expiry = parse_expiry(entry).unwrap_or_else(|| jwt_exp(&access).unwrap_or(0));

    let issuer = entry
        .get("oidc_issuer")
        .and_then(Value::as_str)
        .unwrap_or("https://auth.x.ai")
        .trim_end_matches('/')
        .to_string();
    let token_url = if issuer.is_empty() {
        DEFAULT_TOKEN_URL.to_string()
    } else {
        format!("{issuer}/oauth2/token")
    };
    let client_id = entry
        .get("oidc_client_id")
        .and_then(Value::as_str)
        .context("auth entry has no `oidc_client_id`")?
        .to_string();

    Ok(Auth {
        access,
        refresh,
        expiry,
        token_url,
        client_id,
    })
}

/// 認証処理に必要な文字列がすべて揃っている entry だけを候補にする。
fn is_usable_auth_entry(v: &Value) -> bool {
    ["key", "refresh_token", "oidc_client_id"]
        .into_iter()
        .all(|key| {
            v.get(key)
                .and_then(Value::as_str)
                .is_some_and(|value| !value.is_empty())
        })
}

/// `{"<issuer>::<client_id>": {...}}` 形式から最も新しい使用可能な entry を選ぶ。
/// 単一 entry しか無い一般的ケースで hashmap 順序に依存させないための helper。
fn select_entry(v: &Value) -> Option<&Value> {
    let obj = v.as_object()?;
    // すでに `key` を持つトップレベルなら wrapper 無し形として扱う。
    if is_usable_auth_entry(v) {
        return Some(v);
    }
    // 動的キーの中身から entry を選ぶ。create_time が新しい方を優先。
    let mut best: Option<(&Value, Option<DateTime<Utc>>)> = None;
    for (_, val) in obj {
        // 途中まで書かれた entry や将来追加されるメタデータを、有効な認証情報より
        // 優先しない。parse_auth_document が必要とする 3 項目を選択時にも確認する。
        if !is_usable_auth_entry(val) {
            continue;
        }
        let ts = val
            .get("create_time")
            .and_then(Value::as_str)
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            // Unix 秒へ丸めると、同じ秒に作られた新しい認証情報を選べなくなる。
            .map(|d| d.with_timezone(&Utc));
        best = match best {
            None => Some((val, ts)),
            Some((_, cur)) if ts > cur => Some((val, ts)),
            other => other,
        };
    }
    best.map(|(v, _)| v)
}

fn parse_expiry(v: &Value) -> Option<i64> {
    // auth.json は ISO-8601 の `expires_at` を持つ。旧 fields には `expiry` / `expiry_date`
    // も観測されるので併せて許容する(pixellab.rs / antigravity.rs と同じ寛容ポリシー)。
    for key in ["expires_at", "expiry"] {
        if let Some(s) = v.get(key).and_then(Value::as_str)
            && let Ok(d) = DateTime::parse_from_rfc3339(s)
        {
            return Some(d.timestamp());
        }
    }
    if let Some(ms) = v.get("expiry_date").and_then(Value::as_i64) {
        return Some(ms / 1000);
    }
    None
}

/// JWT の `exp` claim を取り出す。auth.json に expires_at が無いときの二次 fallback。
fn jwt_exp(jwt: &str) -> Option<i64> {
    crate::jwt::claims(jwt)?.get("exp").and_then(Value::as_i64)
}

async fn refresh(client: &Client, auth: &Auth) -> Result<Auth> {
    let form = [
        ("client_id", auth.client_id.as_str()),
        ("grant_type", "refresh_token"),
        ("refresh_token", auth.refresh.as_str()),
    ];
    let (status, body) = post_form(client, &auth.token_url, &form).await?;
    if !status.is_success() {
        let msg = body
            .get("error_description")
            .or_else(|| body.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        // 401 は refresh token が失効している(サインアウトされた等)。ユーザ操作を促す。
        if status == StatusCode::UNAUTHORIZED {
            bail!(
                "Grok OAuth refresh rejected (HTTP 401): {msg}. Re-run `grok login` to \
                 refresh ~/.grok/auth.json."
            );
        }
        bail!(
            "Grok OAuth refresh failed (HTTP {}): {msg}",
            status.as_u16()
        );
    }
    let access = body
        .get("access_token")
        .and_then(Value::as_str)
        .context("refresh response has no access_token")?
        .to_string();
    let refresh = body
        .get("refresh_token")
        .and_then(Value::as_str)
        .unwrap_or(&auth.refresh)
        .to_string();
    let expiry = body
        .get("expires_in")
        .and_then(Value::as_i64)
        .map(|s| Utc::now().timestamp().saturating_add(s))
        .or_else(|| jwt_exp(&access))
        .unwrap_or(0);
    Ok(Auth {
        access,
        refresh,
        expiry,
        token_url: auth.token_url.clone(),
        client_id: auth.client_id.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TempDir, http_client, serve};
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use serde_json::json;

    fn make_jwt(claims: &Value) -> String {
        let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).unwrap());
        format!("hdr.{body}.sig")
    }

    #[test]
    fn number_val_reads_wrapped_and_flat_numbers() {
        // `{val: N}` wrapper と、そのままの N の両方を許容する。
        assert_eq!(number_val(Some(&json!({"val": 1234.0}))), Some(1234.0));
        assert_eq!(number_val(Some(&json!(42))), Some(42.0));
        // wrapper 内部が数値でなければ None(呼び出し側は long window を作らない)。
        assert_eq!(number_val(Some(&json!({"val": "no"}))), None);
        assert_eq!(number_val(None), None);
    }

    #[test]
    fn billing_to_window_reads_weekly_period_and_explicit_percent() {
        let b = json!({"config": {
            "creditUsagePercent": 25.0,
            "currentPeriod": {
                "type": "USAGE_PERIOD_TYPE_WEEKLY",
                "start": "2026-07-01T00:00:00+00:00",
                "end": "2026-07-08T00:00:00+00:00"
            },
            "billingPeriodStart": "2026-07-01T00:00:00+00:00",
            "billingPeriodEnd": "2026-08-01T00:00:00+00:00"
        }});
        let w = billing_to_window(&b).unwrap();
        assert_eq!(w.kind, WindowKind::Weekly);
        assert_eq!(w.used_percent, Some(25.0));
        assert_eq!(
            w.resets_at.unwrap().to_rfc3339(),
            "2026-07-08T00:00:00+00:00"
        );
    }

    #[test]
    fn billing_to_window_missing_percent_is_unknown_not_zero() {
        // 実際の Free 応答は期間だけを返すことがある。従量課金の 0 を枠使用率にしない。
        let b = json!({"config": {
            "onDemandUsed": {"val": 0},
            "onDemandCap": {"val": 0},
            "currentPeriod": {
                "type": "USAGE_PERIOD_TYPE_WEEKLY",
                "start": "2026-10-08T00:00:00+00:00",
                "end": "2026-10-15T00:00:00+00:00"
            },
            "billingPeriodEnd": "2026-10-15T00:00:00+00:00"
        }});
        let w = billing_to_window(&b).unwrap();
        assert_eq!(w.kind, WindowKind::Weekly);
        assert_eq!(w.used_percent, None);
        assert!(w.resets_at.is_some());
    }

    #[test]
    fn recent_cli_rejection_is_separate_from_weekly_credits() {
        let now = DateTime::parse_from_rfc3339("2026-10-10T09:14:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let rejection = serde_json::json!({
            "ts": "2026-10-10T09:12:00Z",
            "msg": "shell.turn.inference_failed",
            "ctx": {
                "kind": "rate_limited",
                "message": "subscription:free-usage-exhausted: You've used all the included free usage for model grok-4.7 for now. Usage resets over a rolling 24-hour window — tokens (actual/limit): 621436/600000."
            }
        });
        let observation = parse_recent_limit_observation(&rejection.to_string(), now).unwrap();
        assert_eq!(observation.model, "grok-4.7");
        assert_eq!(observation.used_tokens, 621436);
        assert_eq!(observation.limit_tokens, 600000);

        let success =
            serde_json::json!({"ts":"2026-10-10T09:13:00Z","msg":"shell.turn.inference_done"});
        let log = format!("{rejection}\n{success}");
        assert!(parse_recent_limit_observation(&log, now).is_some());
        assert!(
            parse_recent_limit_observation(
                &rejection.to_string(),
                now + chrono::Duration::hours(25)
            )
            .is_none()
        );
    }

    #[test]
    fn limit_observation_is_read_from_the_end_of_the_log() {
        let now = DateTime::parse_from_rfc3339("2026-10-10T09:14:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let rejection = json!({
            "ts": "2026-10-10T09:12:00Z",
            "msg": "shell.turn.inference_failed",
            "ctx": {
                "kind": "rate_limited",
                "message": "subscription:free-usage-exhausted: You've used all the included free usage for model grok-4.7 for now. Usage resets over a rolling 24-hour window — tokens (actual/limit): 621436/600000."
            }
        });
        // 3 バイト文字で 1 MiB を超える行。末尾の読み取りは、文字と行の途中から始まる。
        let long_line = "あ".repeat(400_000);
        for (log, found) in [
            // 全体を読めるときは、先頭の行も捨てない。
            (format!("{rejection}\n"), true),
            (format!("{long_line}\n{rejection}\n"), true),
            // 末尾 1 MiB より前の記録は読まない。
            (format!("{rejection}\n{long_line}\n"), false),
            (String::new(), false),
        ] {
            let dir = TempDir::new();
            let auth = dir.write("auth.json", "{}");
            assert!(read_limit_observation(&auth, now).is_none(), "ログが無い");
            dir.write("logs/unified.jsonl", &log);
            let model = read_limit_observation(&auth, now).map(|observation| observation.model);
            assert_eq!(model.as_deref(), found.then_some("grok-4.7"));
        }
    }

    #[test]
    fn unrelated_errors_do_not_claim_a_free_usage_limit() {
        let now = DateTime::parse_from_rfc3339("2026-10-10T09:14:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let event = serde_json::json!({
            "ts":"2026-10-10T09:12:00Z",
            "msg":"shell.turn.inference_failed",
            "ctx":{"kind":"rate_limit","message":"HTTP 429 temporary"}
        });
        assert!(parse_recent_limit_observation(&event.to_string(), now).is_none());
    }

    #[test]
    fn billing_to_window_clamps_explicit_percent() {
        let b = json!({"config": {
            "creditUsagePercent": 150.0,
            "currentPeriod": {"type":"USAGE_PERIOD_TYPE_MONTHLY","end":"2026-08-01T00:00:00+00:00"}
        }});
        let w = billing_to_window(&b).unwrap();
        assert_eq!(w.kind, WindowKind::Monthly);
        assert_eq!(w.used_percent, Some(100.0));
    }

    #[test]
    fn explicit_zero_is_distinct_from_missing_percent() {
        let b = json!({"config": {
            "creditUsagePercent": 0,
            "currentPeriod": {"type":"USAGE_PERIOD_TYPE_WEEKLY","end":"2026-10-15T00:00:00Z"}
        }});
        assert_eq!(billing_to_window(&b).unwrap().used_percent, Some(0.0));
    }

    #[test]
    fn legacy_billing_amount_does_not_become_a_quota() {
        let b = json!({"config": {"monthlyLimit":{"val":0},"used":{"val":0},"billingPeriodEnd":"2026-08-01T00:00:00Z"}});
        assert!(billing_to_window(&b).is_none());
    }

    #[test]
    fn plan_label_prefers_subscription_then_free() {
        // subscriptionTier が入っていればそれをそのまま plan として表示。
        let paid = json!({"subscriptionTier": "SuperGrok"});
        assert_eq!(plan_label(&paid).as_deref(), Some("SuperGrok"));

        // Free tier(subscriptionTier=null)は "Free"。hasGrokCodeAccess で分岐しない。
        let free_with_build = json!({"subscriptionTier": null, "hasGrokCodeAccess": true});
        assert_eq!(plan_label(&free_with_build).as_deref(), Some("Free"));
        let free_no_build = json!({"subscriptionTier": null, "hasGrokCodeAccess": false});
        assert_eq!(plan_label(&free_no_build).as_deref(), Some("Free"));
    }

    #[test]
    fn build_usage_pulls_email_and_long_from_billing() {
        let user = json!({
            "email": "you@example.com",
            "subscriptionTier": "SuperGrok",
            "hasGrokCodeAccess": true,
        });
        let billing = json!({"config": {
            "creditUsagePercent": 20.0,
            "currentPeriod": {"type":"USAGE_PERIOD_TYPE_WEEKLY","end":"2026-08-01T00:00:00+00:00"},
        }});
        let u = build_usage(&user, Some(&billing));
        assert_eq!(u.email.as_deref(), Some("you@example.com"));
        assert_eq!(u.plan.as_deref(), Some("SuperGrok"));
        assert!(u.short.is_none());
        let w = u.long.as_ref().unwrap();
        assert_eq!(w.kind, WindowKind::Weekly);
        assert_eq!(w.used_percent, Some(20.0));
    }

    /// 実際の Free の credits 応答 (2026-11 に取得したものと同じ形)。
    fn free_credits_billing(percent: Option<f64>) -> Value {
        let mut config = json!({
            "currentPeriod": {
                "type": "USAGE_PERIOD_TYPE_WEEKLY",
                "start": "2026-11-01T00:00:00+00:00",
                "end": "2026-11-08T00:00:00+00:00"
            },
            "onDemandCap": {"val": 0},
            "onDemandUsed": {"val": 0},
            "isUnifiedBillingUser": true,
            "prepaidBalance": {"val": 0},
            "billingPeriodStart": "2026-11-01T00:00:00+00:00",
            "billingPeriodEnd": "2026-11-08T00:00:00+00:00"
        });
        if let Some(percent) = percent {
            config["creditUsagePercent"] = json!(percent);
        }
        json!({ "config": config })
    }

    #[test]
    fn free_account_without_percent_gets_no_weekly_window() {
        // 使用率の無い期間だけの窓は、常に空のバーと「待てば戻る」リセットに見えるので作らない。
        let user = json!({"email": "y@x.test", "subscriptionTier": null});
        let u = build_usage(&user, Some(&free_credits_billing(None)));
        assert_eq!(u.plan.as_deref(), Some("Free"));
        assert!(u.long.is_none());
        assert!(u.short.is_none());
    }

    #[test]
    fn free_account_keeps_an_explicit_percent_including_zero() {
        let user = json!({"subscriptionTier": null});
        for percent in [0.0, 37.5] {
            let u = build_usage(&user, Some(&free_credits_billing(Some(percent))));
            let w = u.long.expect("明示された使用率の窓は残す");
            assert_eq!(w.kind, WindowKind::Weekly);
            assert_eq!(w.used_percent, Some(percent));
        }
    }

    #[test]
    fn paid_or_unknown_tier_keeps_the_unknown_window() {
        // Free と確定できないときは、使用率が欠けても期間とリセットを残す (表示は usage unknown)。
        for user in [
            json!({"subscriptionTier": "SuperGrok"}),
            json!({"email": "y@x.test"}),
        ] {
            let w = build_usage(&user, Some(&free_credits_billing(None)))
                .long
                .expect("Free と確定しない行の窓は残す");
            assert_eq!(w.used_percent, None);
            assert!(w.resets_at.is_some());
        }
    }

    #[test]
    fn build_usage_without_billing_leaves_long_none() {
        // billing 取得に失敗しても plan / email だけは出る(row は "quota なし" 表示)。
        let user = json!({"email": "y@x.test", "subscriptionTier": null});
        let u = build_usage(&user, None);
        assert_eq!(u.email.as_deref(), Some("y@x.test"));
        assert_eq!(u.plan.as_deref(), Some("Free"));
        assert!(u.short.is_none());
        assert!(u.long.is_none());
    }

    #[test]
    fn select_entry_picks_newest_by_create_time() {
        // 実 auth.json は `"<issuer>::<client_id>": {...}` の 1 entry だが、
        // 複数 entry が混じっても create_time で最新を選ぶ。
        let older = json!({
            "key": "old-token",
            "refresh_token": "old-refresh",
            "oidc_issuer": "https://auth.x.ai",
            "oidc_client_id": "client-1",
            "create_time": "2026-06-01T00:00:00Z",
        });
        let newer = json!({
            "key": "new-token",
            "refresh_token": "new-refresh",
            "oidc_issuer": "https://auth.x.ai",
            "oidc_client_id": "client-2",
            "create_time": "2026-07-01T00:00:00Z",
        });
        let doc = json!({
            "https://auth.x.ai::client-1": older,
            "https://auth.x.ai::client-2": newer,
        });
        let entry = select_entry(&doc).unwrap();
        assert_eq!(entry.get("key").and_then(Value::as_str), Some("new-token"));
    }

    #[test]
    fn parse_auth_document_skips_newer_unusable_entry() {
        let doc = json!({
            "https://auth.x.ai::valid": {
                "key": "valid-token",
                "refresh_token": "valid-refresh",
                "oidc_issuer": "https://auth.x.ai",
                "oidc_client_id": "valid-client",
                "create_time": "2026-06-01T00:00:00Z",
            },
            "https://auth.x.ai::incomplete": {
                "key": "partial-token",
                "create_time": "2026-07-01T00:00:00Z",
            },
            "https://auth.x.ai::empty": {
                "key": "",
                "refresh_token": "empty-refresh",
                "oidc_client_id": "empty-client",
                "create_time": "2026-08-01T00:00:00Z",
            },
        });

        let auth = parse_auth_document(&doc.to_string()).unwrap();
        assert_eq!(auth.access, "valid-token");
        assert_eq!(auth.refresh, "valid-refresh");
        assert_eq!(auth.client_id, "valid-client");
    }

    #[test]
    fn select_entry_preserves_subsecond_create_time() {
        let entry = |key: &str, created: &str| {
            json!({
                "key": key,
                "refresh_token": "test-refresh",
                "oidc_client_id": "test-client",
                "create_time": created,
            })
        };
        let doc = json!({
            "a-older": entry("old-token", "2026-07-01T00:00:00.100Z"),
            "z-newer": entry("new-token", "2026-07-01T00:00:00.900Z"),
        });
        assert_eq!(select_entry(&doc).unwrap()["key"], "new-token");
    }

    #[test]
    fn select_entry_reads_flat_document_as_entry() {
        // 動的キー wrapper が無く、直下に key / refresh_token がある形も許容する。
        let doc = json!({
            "key": "flat-token",
            "refresh_token": "flat-refresh",
            "oidc_client_id": "client",
        });
        let entry = select_entry(&doc).unwrap();
        assert_eq!(entry.get("key").and_then(Value::as_str), Some("flat-token"));
    }

    #[test]
    fn parse_expiry_prefers_expires_at_iso() {
        let entry = json!({"expires_at": "2026-07-15T12:09:17.346427Z"});
        let ts = parse_expiry(&entry).unwrap();
        assert!(ts > 1_784_000_000);
    }

    #[test]
    fn parse_expiry_falls_back_to_expiry_date_ms() {
        // millisecond epoch も許容(pixellab / antigravity と同じ)。
        let entry = json!({"expiry_date": 1_784_000_000_000_i64});
        assert_eq!(parse_expiry(&entry), Some(1_784_000_000));
    }

    #[test]
    fn jwt_exp_extracts_claim() {
        let jwt = make_jwt(&json!({"exp": 1_784_117_357_i64, "sub": "u"}));
        assert_eq!(jwt_exp(&jwt), Some(1_784_117_357));
        assert_eq!(jwt_exp("garbage"), None);
    }

    #[test]
    fn expires_in_saturates_for_extreme_expiry() {
        let auth = |expiry| Auth {
            access: String::new(),
            refresh: String::new(),
            expiry,
            token_url: String::new(),
            client_id: String::new(),
        };
        assert_eq!(auth(i64::MIN).expires_in(), i64::MIN);
        assert!(auth(i64::MAX).expires_in() > 0);
    }

    #[test]
    fn parse_auth_document_reads_real_shape() {
        // 動的キー wrapper + `key`(access JWT)の 実 auth.json 形をパースできる。
        let jwt = make_jwt(&json!({"exp": Utc::now().timestamp() + 3600}));
        let doc = json!({
            "https://auth.x.ai::abc": {
                "key": jwt,
                "refresh_token": "REFRESH",
                "auth_mode": "oidc",
                "create_time": "2026-07-15T06:09:17Z",
                "expires_at": "2026-07-15T12:09:17Z",
                "oidc_issuer": "https://auth.x.ai",
                "oidc_client_id": "abc",
            }
        });
        let auth = parse_auth_document(&doc.to_string()).unwrap();
        assert_eq!(auth.refresh, "REFRESH");
        assert_eq!(auth.client_id, "abc");
        // oidc_issuer を優先し、末尾スラッシュなしで token endpoint を組み立てる。
        assert_eq!(auth.token_url, "https://auth.x.ai/oauth2/token");
    }

    #[test]
    fn parse_auth_document_defaults_issuer_when_missing() {
        // 動的キー wrapper 無し + oidc_issuer 未指定 → default (auth.x.ai) を採用する。
        let doc = json!({
            "key": "flat-token",
            "refresh_token": "flat-refresh",
            "oidc_client_id": "cid",
        });
        let auth = parse_auth_document(&doc.to_string()).unwrap();
        assert_eq!(auth.access, "flat-token");
        assert_eq!(auth.token_url, "https://auth.x.ai/oauth2/token");
    }

    #[test]
    fn parse_auth_document_errors_without_refresh_token() {
        // access token だけあっても、refresh 経路が張れないので拒否する。
        let doc = json!({"key": "only-access", "oidc_client_id": "cid"});
        assert!(parse_auth_document(&doc.to_string()).is_err());
    }

    fn expired_auth(token_url: String) -> Auth {
        Auth {
            access: "old-access".to_string(),
            refresh: "old-refresh".to_string(),
            expiry: 1,
            token_url,
            client_id: "cid".to_string(),
        }
    }

    #[tokio::test]
    async fn refresh_follows_token_rotation_and_finds_the_new_expiry() {
        let exp = Utc::now().timestamp() + 7200;
        let jwt = make_jwt(&json!({ "exp": exp }));
        let (base, requests) = serve(vec![
            (
                200,
                json!({"access_token": "a1", "refresh_token": "r1", "expires_in": 3600})
                    .to_string(),
            ),
            (200, json!({ "access_token": jwt }).to_string()),
            (200, json!({"access_token": "opaque"}).to_string()),
        ]);
        let client = http_client();
        let auth = expired_auth(format!("{base}/oauth2/token"));

        let before = Utc::now().timestamp();
        let rotated = refresh(&client, &auth).await.unwrap();
        assert_eq!(rotated.access, "a1");
        assert_eq!(rotated.refresh, "r1");
        assert!((before + 3600..=Utc::now().timestamp() + 3600).contains(&rotated.expiry));
        assert_eq!(rotated.token_url, auth.token_url);
        assert_eq!(rotated.client_id, "cid");
        let sent = requests.recv().unwrap();
        assert!(sent.starts_with("POST /oauth2/token "), "{sent}");
        assert!(
            sent.ends_with("client_id=cid&grant_type=refresh_token&refresh_token=old-refresh"),
            "{sent}"
        );

        // 更新用のトークンを返さない応答は「据え置き」。期限は JWT の `exp` から補う。
        let kept = refresh(&client, &auth).await.unwrap();
        assert_eq!(kept.refresh, "old-refresh");
        assert_eq!(kept.expiry, exp);
        // どこにも期限が無ければ、有効と推測せず期限切れとして扱う。
        let unknown = refresh(&client, &auth).await.unwrap();
        assert_eq!(unknown.expires_in(), 0);
    }

    #[tokio::test]
    async fn refresh_failures_ask_for_a_new_login_only_when_the_token_was_rejected() {
        let (base, _requests) = serve(vec![
            (401, r#"{"error":"invalid_grant"}"#),
            (400, r#"{"error":"e","error_description":"unknown token"}"#),
            (503, "maintenance"),
            (200, r#"{"token_type":"Bearer"}"#),
        ]);
        let client = http_client();
        let auth = expired_auth(format!("{base}/oauth2/token"));
        for (expected, login, retryable) in [
            ("HTTP 401): invalid_grant", true, false),
            ("HTTP 400): unknown token", false, false),
            ("HTTP 503", false, true),
            ("no access_token", false, false),
        ] {
            let error = refresh(&client, &auth).await.err().unwrap();
            let text = error.to_string();
            assert!(text.contains(expected), "{text}");
            assert_eq!(text.contains("grok login"), login, "{text}");
            assert_eq!(crate::http::is_retryable(&error), retryable, "{text}");
        }
    }

    #[test]
    fn is_auth_error_detects_401_403() {
        assert!(is_auth_error(&anyhow::anyhow!(
            "fetching /v1/user: HTTP 401 from ..."
        )));
        assert!(is_auth_error(&anyhow::anyhow!("HTTP 403 from ...")));
        assert!(!is_auth_error(&anyhow::anyhow!("connection refused")));
    }

    #[test]
    fn is_auth_error_ignores_retryable_cloudflare_challenge() {
        // http.rs が実際に組み立てる文言をそのまま使う。"(HTTP 403)" を含むため
        // 素朴な部分一致では auth 失敗と区別できず、無駄な refresh の末に
        // "Re-run `grok login`" という誤った案内が出ていた。
        let challenge = crate::http::retryable_error(
            "Cloudflare challenge (HTTP 403). Open the site in this Chrome profile to \
             refresh its session, then retry."
                .to_string(),
        );
        assert!(crate::http::is_retryable(&challenge));
        assert!(!is_auth_error(&challenge));

        // context で包んでも marker は chain に残るので判定は変わらない。
        let wrapped = challenge.context("fetching /v1/user");
        assert!(!is_auth_error(&wrapped));

        // marker の無い素の 401/403 は従来どおり auth 失敗のまま。
        assert!(is_auth_error(&anyhow::anyhow!(
            "HTTP 403 from https://cli-chat-proxy.grok.com/v1/user: {{\"detail\":\"nope\"}}"
        )));
        // retryable な 429 / 5xx も refresh ではなく再試行に回す。
        assert!(!is_auth_error(&crate::http::retryable_error(
            "HTTP 503 from https://cli-chat-proxy.grok.com/v1/user: HTTP 401 unrelated".to_string()
        )));
    }

    #[test]
    fn available_respects_explicit_disable() {
        // 明示的な enabled=false は他条件を無視して常に false。
        let cfg = GrokCfg {
            enabled: Some(false),
            auth_path: Some("/does/not/exist".to_string()),
            label: None,
        };
        assert!(!available(Some(&cfg)));
    }
}
