//! serialize 可能な report DTO。`--json`(serialize)と `--statusline`
//! (cached file から deserialize して render)で共有する。
//! schema を 1 つにすることで、statusline は `--json` の出力をそのまま描画する。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::model::{
    AccountReport, LimitObservation, ManualReset, Provider, ResetKind, Window, WindowKind,
};

#[derive(Serialize, Deserialize)]
pub struct LimitObservationOut {
    pub model: String,
    pub observed_at: String,
    pub used_tokens: u64,
    pub limit_tokens: u64,
}

impl From<&LimitObservation> for LimitObservationOut {
    fn from(value: &LimitObservation) -> Self {
        Self {
            model: value.model.clone(),
            observed_at: value.observed_at.to_rfc3339(),
            used_tokens: value.used_tokens,
            limit_tokens: value.limit_tokens,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ManualResetOut {
    pub kind: ResetKind,
    pub remaining: Option<u64>,
    /// RFC 3339 の絶対期限。キャッシュ描画時にも失効を判定する。
    pub expires_at: Option<String>,
    #[serde(default)]
    pub paused: bool,
}

impl From<&ManualReset> for ManualResetOut {
    fn from(reset: &ManualReset) -> Self {
        Self {
            kind: reset.kind,
            remaining: reset.remaining,
            expires_at: reset.expires_at.map(|time| time.to_rfc3339()),
            paused: reset.paused,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct WindowOut {
    /// window の実周期。旧 cache には存在しないため optional とし、描画時に従来値へ
    /// fallback する。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<WindowKind>,
    /// 実測された使用率。`null` は不明であり、実測の 0% と区別する。
    #[serde(default)]
    pub used_percent: Option<f64>,
    /// 絶対 reset time(RFC 3339)。statusline はここから countdown を再計算するため、
    /// cache が古くても正しい "reset までの時間" を表示できる。
    pub resets_at: Option<String>,
    pub resets_in_seconds: Option<i64>,
}

impl WindowOut {
    fn new(w: &Window, now: DateTime<Utc>) -> Self {
        WindowOut {
            kind: Some(w.kind),
            used_percent: w.used_percent,
            resets_at: w.resets_at.map(|r| r.to_rfc3339()),
            resets_in_seconds: w.resets_at.map(|r| (r - now).num_seconds().max(0)),
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct AccountOut {
    pub profile: String,
    pub provider: Provider,
    pub ok: bool,
    pub plan: Option<String>,
    pub email: Option<String>,
    pub profile_email: Option<String>,
    /// config.toml 由来の display label。未設定なら None。
    pub label: Option<String>,
    /// multi-group provider(Antigravity)の model-group label。それ以外は `None`。
    pub group_label: Option<String>,
    /// JSON key は cache / 外部 consumer 互換のため従来名を維持する。
    #[serde(rename = "five_hour")]
    pub short: Option<WindowOut>,
    #[serde(rename = "weekly")]
    pub long: Option<WindowOut>,
    /// 旧キャッシュには存在しないため欠落を許可する。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_resets: Option<Vec<ManualResetOut>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_observation: Option<LimitObservationOut>,
    pub error: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct Report {
    pub generated_at: String,
    pub accounts: Vec<AccountOut>,
}

impl Report {
    pub fn build(reports: &[AccountReport]) -> Self {
        Self::build_at(reports, Utc::now())
    }

    fn build_at(reports: &[AccountReport], now: DateTime<Utc>) -> Self {
        let accounts = reports
            .iter()
            .map(|r| match &r.usage {
                Ok(u) => AccountOut {
                    profile: r.profile_name.clone(),
                    provider: r.provider,
                    ok: true,
                    plan: u.plan.clone(),
                    email: u.email.clone(),
                    profile_email: r.profile_email.clone(),
                    label: r.label.clone(),
                    group_label: r.group_label.clone(),
                    short: u.short.as_ref().map(|w| WindowOut::new(w, now)),
                    long: u.long.as_ref().map(|w| WindowOut::new(w, now)),
                    manual_resets: u
                        .manual_resets
                        .as_ref()
                        .map(|resets| resets.iter().map(ManualResetOut::from).collect()),
                    limit_observation: u.limit_observation.as_ref().map(LimitObservationOut::from),
                    error: None,
                },
                Err(e) => AccountOut {
                    profile: r.profile_name.clone(),
                    provider: r.provider,
                    ok: false,
                    plan: None,
                    email: None,
                    profile_email: r.profile_email.clone(),
                    label: r.label.clone(),
                    group_label: r.group_label.clone(),
                    short: None,
                    long: None,
                    manual_resets: None,
                    limit_observation: None,
                    error: Some(format!("{e:#}")),
                },
            })
            .collect();
        Report {
            generated_at: now.to_rfc3339(),
            accounts,
        }
    }
}

/// CLI のレポートでは、埋め込み API のアカウントに Fable 枠を足して平坦な JSON にする。
#[derive(Serialize, Deserialize)]
pub(crate) struct CliAccount {
    #[serde(flatten)]
    pub(crate) account: AccountOut,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) fable: Option<WindowOut>,
}

impl std::ops::Deref for CliAccount {
    type Target = AccountOut;

    fn deref(&self) -> &Self::Target {
        &self.account
    }
}

impl std::ops::DerefMut for CliAccount {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.account
    }
}

#[cfg(test)]
impl From<AccountOut> for CliAccount {
    fn from(account: AccountOut) -> Self {
        Self {
            account,
            fable: None,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct CliReport {
    pub(crate) generated_at: String,
    pub(crate) accounts: Vec<CliAccount>,
}

impl CliReport {
    pub(crate) fn from_reports(reports: &[AccountReport]) -> Self {
        let now = Utc::now();
        let Report {
            generated_at,
            accounts,
        } = Report::build_at(reports, now);
        let accounts = accounts
            .into_iter()
            .zip(reports)
            .map(|(account, source)| CliAccount {
                account,
                fable: source
                    .usage
                    .as_ref()
                    .ok()
                    .and_then(|usage| usage.fable.as_ref())
                    .map(|window| WindowOut::new(window, now)),
            })
            .collect();
        Self {
            generated_at,
            accounts,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Usage;

    fn report_with(usage: anyhow::Result<Usage>) -> AccountReport {
        AccountReport {
            profile_name: "Work".to_string(),
            profile_email: Some("p@x.test".to_string()),
            label: Some("work".to_string()),
            provider: Provider::Claude,
            group_label: None,
            usage,
        }
    }

    #[test]
    fn build_maps_ok_usage_into_account_out() {
        // 正常系: ok=true、plan/email/window が引き継がれる。
        let usage = Usage {
            email: Some("a@x.test".to_string()),
            plan: Some("Max".to_string()),
            short: Some(Window {
                kind: WindowKind::FiveHour,
                used_percent: Some(42.0),
                resets_at: None,
            }),
            fable: Some(Window {
                kind: WindowKind::Weekly,
                used_percent: Some(0.0),
                resets_at: None,
            }),
            ..Usage::default()
        };
        let reports = [report_with(Ok(usage))];
        let original = serde_json::to_value(Report::build(&reports)).unwrap();
        assert!(original["accounts"][0].get("fable").is_none());
        let report = CliReport::from_reports(&reports);
        assert_eq!(report.accounts.len(), 1);
        let a = &report.accounts[0];
        assert!(a.ok);
        assert_eq!(a.plan.as_deref(), Some("Max"));
        assert_eq!(a.email.as_deref(), Some("a@x.test"));
        assert_eq!(a.profile_email.as_deref(), Some("p@x.test"));
        assert_eq!(a.label.as_deref(), Some("work"));
        assert!(a.error.is_none());
        let w = a.short.as_ref().unwrap();
        assert_eq!(w.kind, Some(WindowKind::FiveHour));
        assert_eq!(w.used_percent, Some(42.0));
        // resets_at 無しなら reset 情報も無い。
        assert!(w.resets_at.is_none());
        assert!(w.resets_in_seconds.is_none());

        // 公開 JSON key は互換性のため five_hour / weekly のまま。
        let json = serde_json::to_value(&report).unwrap();
        let account = &json["accounts"][0];
        assert!(account.get("five_hour").is_some());
        assert!(account.get("weekly").is_some());
        assert!(account.get("short").is_none());
        assert!(account.get("long").is_none());
        assert_eq!(account["five_hour"]["kind"], "five_hour");
        assert!(account["weekly"].is_null());
        assert_eq!(account["fable"]["kind"], "weekly");
        let cached: CliReport = serde_json::from_value(json).unwrap();
        let fable = cached.accounts[0].fable.as_ref().unwrap();
        assert_eq!(fable.used_percent, Some(0.0));
    }

    #[test]
    fn build_maps_err_into_error_row() {
        // 異常系: ok=false、error 文が入り、window は空、機微情報は持ち越さない。
        let report = Report::build(&[report_with(Err(anyhow::anyhow!("boom")))]);
        let a = &report.accounts[0];
        assert!(!a.ok);
        assert!(a.plan.is_none());
        assert!(a.email.is_none());
        assert!(a.short.is_none());
        assert!(a.long.is_none());
        assert!(a.manual_resets.is_none());
        assert!(a.error.as_deref().unwrap().contains("boom"));
        // profile_email / label はエラー行でも保持される(表示名の解決に使うため)。
        assert_eq!(a.profile_email.as_deref(), Some("p@x.test"));
        assert_eq!(a.label.as_deref(), Some("work"));
    }

    #[test]
    fn cli_account_without_fable_keeps_the_original_json() {
        let report = CliReport::from_reports(&[report_with(Ok(Usage::default()))]);
        let account = &report.accounts[0];
        assert_eq!(
            serde_json::to_vec(account).unwrap(),
            serde_json::to_vec(&account.account).unwrap()
        );
    }

    #[test]
    fn limit_observation_survives_json_cache_without_changing_weekly_window() {
        let observed_at = Utc::now();
        let usage = Usage {
            long: Some(Window {
                kind: WindowKind::Weekly,
                used_percent: None,
                resets_at: None,
            }),
            limit_observation: Some(LimitObservation {
                model: "grok-test".into(),
                observed_at,
                used_tokens: 120,
                limit_tokens: 100,
            }),
            ..Default::default()
        };
        let mut account = report_with(Ok(usage));
        account.provider = Provider::Grok;
        let report = Report::build(&[account]);
        let cached: Report =
            serde_json::from_str(&serde_json::to_string(&report).unwrap()).unwrap();
        let row = &cached.accounts[0];
        assert_eq!(row.long.as_ref().unwrap().used_percent, None);
        let observation = row.limit_observation.as_ref().unwrap();
        assert_eq!(observation.model, "grok-test");
        assert_eq!(observation.used_tokens, 120);
        assert_eq!(observation.limit_tokens, 100);
    }

    #[test]
    fn build_clamps_past_reset_to_zero_and_keeps_future_positive() {
        // resets_in_seconds は `.max(0)` で負値にならない(過去リセット→0)。
        let past = Utc::now() - chrono::Duration::hours(3);
        let future = Utc::now() + chrono::Duration::hours(3);
        let usage = Usage {
            short: Some(Window {
                kind: WindowKind::FiveHour,
                used_percent: Some(10.0),
                resets_at: Some(past),
            }),
            long: Some(Window {
                kind: WindowKind::Weekly,
                used_percent: Some(20.0),
                resets_at: Some(future),
            }),
            ..Usage::default()
        };
        let report = Report::build(&[report_with(Ok(usage))]);
        let a = &report.accounts[0];
        // 過去のリセットは 0 に丸められる(負にならない)。
        assert_eq!(a.short.as_ref().unwrap().resets_in_seconds, Some(0));
        // 未来のリセットは正の残秒数。約 3 時間(誤差 60 秒許容)。
        let secs = a.long.as_ref().unwrap().resets_in_seconds.unwrap();
        assert!(
            (secs - 3 * 3600).abs() <= 60,
            "expected ~10800s, got {secs}"
        );
    }

    #[test]
    fn unknown_usage_round_trips_as_null_with_period_and_reset() {
        let reset = Utc::now() + chrono::Duration::days(5);
        let usage = Usage {
            long: Some(Window {
                kind: WindowKind::Weekly,
                used_percent: None,
                resets_at: Some(reset),
            }),
            ..Usage::default()
        };
        let json = serde_json::to_value(Report::build(&[report_with(Ok(usage))])).unwrap();
        assert!(json["accounts"][0]["weekly"]["used_percent"].is_null());
        let report: Report = serde_json::from_value(json).unwrap();
        let window = report.accounts[0].long.as_ref().unwrap();
        assert_eq!(window.kind, Some(WindowKind::Weekly));
        assert_eq!(window.used_percent, None);
        assert!(window.resets_at.is_some());
    }

    #[test]
    fn old_cache_without_window_kind_still_deserializes() {
        let json = r#"{
            "generated_at":"2026-06-15T00:00:00Z",
            "accounts":[{
                "profile":"Work","provider":"claude","ok":true,
                "plan":null,"email":null,"profile_email":null,"label":null,
                "group_label":null,
                "five_hour":{"used_percent":12.0,"resets_at":null,"resets_in_seconds":null},
                "weekly":null,"error":null
            }]
        }"#;
        let report: CliReport = serde_json::from_str(json).unwrap();
        assert_eq!(report.accounts[0].short.as_ref().unwrap().kind, None);
        assert_eq!(
            report.accounts[0].short.as_ref().unwrap().used_percent,
            Some(12.0)
        );
        assert!(report.accounts[0].manual_resets.is_none());
        assert!(report.accounts[0].fable.is_none());
    }

    #[test]
    fn manual_reset_json_round_trip_keeps_unknown_zero_and_absolute_expiry() {
        let expiry = DateTime::parse_from_rfc3339("2026-06-20T05:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let usage = Usage {
            manual_resets: Some(vec![
                ManualReset {
                    kind: ResetKind::Full,
                    remaining: Some(2),
                    expires_at: Some(expiry),
                    paused: true,
                },
                ManualReset {
                    kind: ResetKind::FiveHour,
                    remaining: Some(0),
                    expires_at: None,
                    paused: false,
                },
                ManualReset::unknown(ResetKind::Weekly),
            ]),
            ..Default::default()
        };
        let report = Report::build(&[report_with(Ok(usage))]);
        let mut json = serde_json::to_value(&report).unwrap();
        let resets = &json["accounts"][0]["manual_resets"];
        // 取得側が渡した要素だけを出し、種類を補わない。
        assert_eq!(resets.as_array().map(Vec::len), Some(3));
        assert_eq!(resets[0]["remaining"], 2);
        assert_eq!(resets[0]["expires_at"], expiry.to_rfc3339());
        assert_eq!(resets[0]["paused"], true);
        assert_eq!(resets[1]["remaining"], 0);
        assert!(resets[2]["remaining"].is_null());
        json["accounts"][0]["manual_resets"][2]["kind"] = serde_json::json!("future_kind");
        let loaded: Report = serde_json::from_value(json).unwrap();
        let resets = loaded.accounts[0].manual_resets.as_ref().unwrap();
        assert_eq!(resets[2].kind, ResetKind::Other);
        assert!(resets[2].remaining.is_none());
    }
}
