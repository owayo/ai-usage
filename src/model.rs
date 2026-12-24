//! usage report 用の共有 data model。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Claude,
    Codex,
    Antigravity,
    PixelLab,
    Grok,
}

impl Provider {
    /// 全 provider。`rank` の順に並べる。
    pub(crate) const ALL: [Provider; 5] = [
        Provider::Claude,
        Provider::Codex,
        Provider::Antigravity,
        Provider::PixelLab,
        Provider::Grok,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Provider::Claude => "Claude",
            Provider::Codex => "Codex",
            Provider::Antigravity => "Antigravity",
            Provider::PixelLab => "PixelLab",
            Provider::Grok => "Grok",
        }
    }

    /// statusline の sort rank。Claude、Codex、その他の順。
    pub fn rank(self) -> u8 {
        match self {
            Provider::Claude => 0,
            Provider::Codex => 1,
            Provider::Antigravity => 2,
            Provider::PixelLab => 3,
            Provider::Grok => 4,
        }
    }
}

/// rate-limit window の実際の周期。表示側が provider から周期を推測せず、
/// provider が取得時点で正しい意味を付与する。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowKind {
    FiveHour,
    Daily,
    Weekly,
    Monthly,
}

impl WindowKind {
    pub fn label(self) -> &'static str {
        match self {
            WindowKind::FiveHour => "5h",
            WindowKind::Daily => "1d",
            WindowKind::Weekly => "1w",
            WindowKind::Monthly => "1m",
        }
    }
}

/// 単一の rate-limit window。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Window {
    pub kind: WindowKind,
    /// 実測された使用率。取得できない場合は `None` とし、0% と区別する。
    pub used_percent: Option<f64>,
    pub resets_at: Option<DateTime<Utc>>,
}

/// Grok CLI が会話時に受け取った24時間枠の拒否応答。取得 API の週次枠とは別。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LimitObservation {
    pub model: String,
    pub observed_at: DateTime<Utc>,
    pub used_tokens: u64,
    pub limit_tokens: u64,
}

/// 手動で回復できる利用枠。通常の自動リセット時刻とは独立した情報。
/// 提供元が種類を増やすたびに variant が増えるため、ライブラリの利用者には網羅的な
/// match を求めない (未知の値は JSON でも `Other` として読む)。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ResetKind {
    Full,
    /// Claude の Fable のリセット (`gives_back_weekly`)。新モデルの公開時に配られる。claude.ai の
    /// 説明では、Fable の上限をリセットし、今週の Fable の使用量を週間上限の計算から除外する。
    /// 設定画面は回復する枠 (`clears`) に関係なくこの種類にまとめる。
    Fable,
    FiveHour,
    Weekly,
    #[serde(other)]
    Other,
}

impl ResetKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Fable => "fable",
            Self::FiveHour => "5h",
            Self::Weekly => "1w",
            Self::Other => "other",
        }
    }

    /// claude.ai の設定画面の並び (full, fable, session, other) に合わせた種類の順。
    /// ai-usage の表示は週間枠をリセットする種類だけを 1 つの回数にまとめるので、この順を使わない。
    /// ライブラリの利用者向けに公開 API として残す。
    pub fn rank(self) -> u8 {
        match self {
            Self::Full => 0,
            Self::Fable => 1,
            Self::FiveHour => 2,
            Self::Weekly => 3,
            Self::Other => 4,
        }
    }

    /// 通常の週間枠 (`seven_day`、`1w` と描く枠) そのものをリセットする種類か。手動リセットの
    /// 表示はこの種類だけを数える。Fable のリセットは、Fable の上限をリセットし、今週の Fable の
    /// 使用量を週間上限の計算から外すもので、週間枠そのものはリセットしないため含めない。
    /// 種類を足したら、ここで表示に含めるかを決める (網羅 match なのでコンパイラが求める)。
    pub(crate) fn restores_weekly_window(self) -> bool {
        match self {
            Self::Full | Self::Weekly => true,
            Self::Fable | Self::FiveHour | Self::Other => false,
        }
    }
}

/// 同じ種類でも期限が異なる付与分は別々に保持する。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ManualReset {
    pub kind: ResetKind,
    /// None は不明。取得できた 0 回と区別する。
    pub remaining: Option<u64>,
    pub expires_at: Option<DateTime<Utc>>,
    /// 付与分は残っているが、提供元が利用を一時停止している。
    pub paused: bool,
}

impl ManualReset {
    pub fn unknown(kind: ResetKind) -> Self {
        Self {
            kind,
            remaining: None,
            expires_at: None,
            paused: false,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Usage {
    pub email: Option<String>,
    pub plan: Option<String>,
    /// 左側の短期スロット。通常は 5 時間だが、provider によっては日次。
    pub short: Option<Window>,
    /// 右側の長期スロット。週次または月次。
    pub long: Option<Window>,
    /// Claude がアカウント単位で報告する Fable の週間枠。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fable: Option<Window>,
    /// None は取得対象外。取得失敗は種類ごとの remaining = None で表す。
    pub manual_resets: Option<Vec<ManualReset>>,
    /// 直近の会話時に確認された制限。現在の使用率とは混同しない。
    pub limit_observation: Option<LimitObservation>,
}

/// 表示可能な usage 1 行。provider fetch は 1 行以上を返す。多くの provider は
/// group なしの単一行(`group_label = None`)だが、Antigravity は model group
/// ("Gemini", "Claude & GPT")ごとに tag 付きの行を返す。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UsageRow {
    /// usage を group 分割する provider の model-group label。
    pub group_label: Option<String>,
    pub usage: Usage,
}

impl UsageRow {
    /// 単一の `Usage` を group なしの 1 行として包む(Claude/Codex)。
    pub fn single(usage: Usage) -> Vec<UsageRow> {
        vec![UsageRow {
            group_label: None,
            usage,
        }]
    }
}

/// account 行 1 件の query 結果。1 つの Chrome profile または OAuth token の中の
/// 1 provider、Antigravity ではさらにその中の 1 model group を表す。
pub struct AccountReport {
    pub profile_name: String,
    /// Chrome profile の account email(Local State 由来)。現在 active な session account の
    /// highlight 照合に使う。
    pub profile_email: Option<String>,
    /// config.toml 由来の display label。未設定なら None。
    pub label: Option<String>,
    pub provider: Provider,
    /// multi-group provider(Antigravity)の model-group label。それ以外は `None`。
    pub group_label: Option<String>,
    pub usage: anyhow::Result<Usage>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_labels_and_ranks_cover_every_variant() {
        let cases = [
            (Provider::Claude, "Claude", 0),
            (Provider::Codex, "Codex", 1),
            (Provider::Antigravity, "Antigravity", 2),
            (Provider::PixelLab, "PixelLab", 3),
            (Provider::Grok, "Grok", 4),
        ];

        for (provider, label, rank) in cases {
            assert_eq!(provider.label(), label);
            assert_eq!(provider.rank(), rank);
        }
        // 全 provider を除外したかの判定に使う一覧。漏れると、残った 1 つを取得しなくなる。
        assert_eq!(Provider::ALL, cases.map(|(provider, _, _)| provider));
    }

    #[test]
    fn provider_json_names_remain_lowercase() {
        let cases = [
            (Provider::Claude, "\"claude\""),
            (Provider::Codex, "\"codex\""),
            (Provider::Antigravity, "\"antigravity\""),
            (Provider::PixelLab, "\"pixellab\""),
            (Provider::Grok, "\"grok\""),
        ];

        for (provider, json) in cases {
            assert_eq!(serde_json::to_string(&provider).unwrap(), json);
            assert_eq!(serde_json::from_str::<Provider>(json).unwrap(), provider);
        }
    }

    #[test]
    fn window_kind_labels_and_json_names_cover_every_variant() {
        let cases = [
            (WindowKind::FiveHour, "5h", "\"five_hour\""),
            (WindowKind::Daily, "1d", "\"daily\""),
            (WindowKind::Weekly, "1w", "\"weekly\""),
            (WindowKind::Monthly, "1m", "\"monthly\""),
        ];

        for (kind, label, json) in cases {
            assert_eq!(kind.label(), label);
            assert_eq!(serde_json::to_string(&kind).unwrap(), json);
            assert_eq!(serde_json::from_str::<WindowKind>(json).unwrap(), kind);
        }
    }

    #[test]
    fn reset_kind_labels_json_names_ranks_and_weekly_resets_cover_every_variant() {
        // 並びは claude.ai の設定画面と同じく full、fable、セッション枠、その他の順。
        // 手動リセットの表示に数えるのは、週間枠そのものをリセットする full と weekly だけ。
        let cases = [
            (ResetKind::Full, "full", "\"full\"", 0, true),
            (ResetKind::Fable, "fable", "\"fable\"", 1, false),
            (ResetKind::FiveHour, "5h", "\"five_hour\"", 2, false),
            (ResetKind::Weekly, "1w", "\"weekly\"", 3, true),
            (ResetKind::Other, "other", "\"other\"", 4, false),
        ];
        for (kind, label, json, rank, weekly) in cases {
            assert_eq!(kind.label(), label);
            assert_eq!(kind.rank(), rank);
            assert_eq!(kind.restores_weekly_window(), weekly, "{kind:?}");
            assert_eq!(serde_json::to_string(&kind).unwrap(), json);
            assert_eq!(serde_json::from_str::<ResetKind>(json).unwrap(), kind);
        }
        // 後の版が足した種類は、旧版のキャッシュ描画でも失敗させずに other として読む (表示はしない)。
        assert_eq!(
            serde_json::from_str::<ResetKind>("\"future_kind\"").unwrap(),
            ResetKind::Other
        );
    }
}
