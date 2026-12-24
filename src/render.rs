//! human table、JSON、compact colored statusline の rendering。
//!
//! table / statusline / 行ソートはサブモジュールに分かれ、色は `palette` に集める。
//! ディスク容量の行 (TUI のディスク欄と `--disk`) は `disk` が組み立てる。
//! このファイルはレンダラー間で共有する行の解決(表示名・active 判定)と、
//! 15 行で足りる JSON 出力を持つ。

#[cfg(test)]
mod color_parity;
mod disk;
mod manual_resets;
mod palette;
mod reset;
mod sort;
mod statusline;
mod table;
mod tui;

pub use disk::{disk_json, disk_text};
pub use statusline::{StatuslineOpts, statusline};
pub use table::table;
pub use tui::{Fetch as TuiFetch, run as tui};

use std::io::{self, Write};

use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::SortKey;
use crate::model::{Provider, WindowKind};
use crate::report::{CliAccount, CliReport, LimitObservationOut};

/// 使用率が不明な窓に、バーと `--%` の代わりに出す文字。
const UNKNOWN_USAGE: &str = "usage unknown";

/// 使用率が不明なときの表示を、バーと使用率が占めるはずだった `slot` 桁に左寄せで収める。
/// 消灯したバーは実測の 0% と見分けられないので、不明であることを文字で書く。
/// 13 桁に満たない狭い欄では `unknown` に縮める。
fn unknown_usage(slot: usize) -> String {
    let text = if slot >= UNKNOWN_USAGE.len() {
        UNKNOWN_USAGE
    } else {
        "unknown"
    };
    format!("{text:<slot$}")
}

/// 会話時に観測した制限の経過時間。24時間枠を過ぎた記録は表示しない。
///
/// 記録を出さなくなっても、その枠が使えるようになったとは限らない。表示から消えるのは
/// 履歴だけで、現在の使用率は不明のまま。
fn limit_observation_age(observation: &LimitObservationOut, now: DateTime<Utc>) -> Option<String> {
    let observed = parse_utc(&observation.observed_at)?;
    let age = (now - observed).num_seconds();
    if !(0..=86_400).contains(&age) {
        return None;
    }
    Some(if age < 60 {
        "<1m".to_string()
    } else if age < 3_600 {
        format!("{}m", age / 60)
    } else {
        format!("{}h", age / 3_600)
    })
}

/// provider 側の email を優先し、表示・照合に使えない値なら Chrome profile 側へ
/// フォールバックする。空文字と local-part のない値で有効な profile email を遮らない。
fn preferred_email<'a>(
    provider_email: Option<&'a str>,
    profile_email: Option<&'a str>,
) -> Option<&'a str> {
    let usable = |email: Option<&'a str>| {
        let email = email?.trim();
        let (local, domain) = email.split_once('@')?;
        (!local.is_empty() && !domain.is_empty() && !domain.contains('@')).then_some(email)
    };
    usable(provider_email).or_else(|| usable(profile_email))
}

/// user に表示する account label。config label があればそれを使い、なければ provider account
/// email の username 部(例: `work@example.com` → `work`)に fallback する。さらに Chrome
/// profile email の username、profile 名の順で fallback する。
fn display_name<'a>(
    label: Option<&'a str>,
    email: Option<&'a str>,
    profile_email: Option<&'a str>,
    profile: &'a str,
) -> String {
    if let Some(l) = label.filter(|s| !s.is_empty()) {
        return l.to_string();
    }
    preferred_email(email, profile_email)
        .and_then(|e| e.split('@').next())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| profile.to_string())
}

/// highlight する "active" account の指定方法。default path は `.claude.json` から
/// signed-in email を解決する。特定 account を操作する caller は、host tool が現在
/// signed-in している account と独立に、profile 名(+任意 provider)で pin できる。
pub struct ActiveTarget {
    pub email: Option<String>,
    pub profile: Option<String>,
    pub provider: Option<Provider>,
}

/// 行が active かどうかを判定し、`(matched, reason)` を返す。reason は `--debug` で
/// non-match の理由を説明する。profile targeting は優先度が高く任意 provider を指せる。
/// email targeting は従来どおり、一致する Claude 行だけを highlight する。
fn is_active_row(
    target: &ActiveTarget,
    provider: Provider,
    profile: &str,
    row_email: Option<&str>,
) -> (bool, &'static str) {
    if let Some(want) = target.profile.as_deref() {
        if !profile.eq_ignore_ascii_case(want) {
            return (false, "profile_mismatch");
        }
        return match target.provider {
            Some(pv) if provider != pv => (false, "provider_mismatch"),
            Some(_) => (true, "profile_provider_match"),
            None if provider == Provider::Claude => (true, "profile_match_claude"),
            None => (false, "provider_not_claude"),
        };
    }
    if let Some(want) = target.email.as_deref() {
        if provider != Provider::Claude {
            return (false, "provider_not_claude");
        }
        return match row_email {
            Some(got) if got.eq_ignore_ascii_case(want) => (true, "email_match"),
            Some(_) => (false, "email_mismatch"),
            None => (false, "no_row_email"),
        };
    }
    (false, "no_active_target")
}

/// `--debug` 用に、行ごとの診断情報を JSONL で stderr に出す。stdout は rendered output 専用の
/// ため、pipe された statusline/JSON を壊さない。secret ではない field
/// (provider/profile/email/decision)だけを log する。
fn debug_row(
    provider: Provider,
    profile: &str,
    row_email: Option<&str>,
    matched: bool,
    reason: &str,
) {
    eprintln!(
        "{}",
        serde_json::json!({
            "event": "row_match",
            "provider": provider.label(),
            "profile": profile,
            "row_email": row_email,
            "matched": matched,
            "reason": reason,
        })
    );
}

/// statusline の active 判定と `--debug` 診断出力をまとめて行う。
fn resolve_active(
    active: Option<&ActiveTarget>,
    provider: Provider,
    profile: &str,
    row_email: Option<&str>,
    debug: bool,
) -> bool {
    let (is_active, reason) = match active {
        Some(t) => is_active_row(t, provider, profile, row_email),
        None => (false, "no_active_target"),
    };
    if debug {
        debug_row(provider, profile, row_email, is_active, reason);
    }
    is_active
}

/// `kind` が無い旧 JSON cache の長期 label。旧形式では周期情報を保持していないため、
/// provider ごとの従来値へ fallback する。
fn legacy_long_window_label(p: Provider) -> &'static str {
    match p {
        // PixelLab は月次生成枠、Grok は月次サイクル(billingPeriod)。それ以外は週次。
        Provider::PixelLab | Provider::Grok => "1m",
        _ => "1w",
    }
}

/// 新しい report は window 自身の kind を正とする。kind を持たない旧 cache のみ、
/// 呼び出し元が渡す従来 label に fallback する。
fn window_label(kind: Option<WindowKind>, legacy: &'static str) -> &'static str {
    kind.map(WindowKind::label).unwrap_or(legacy)
}

fn parse_utc(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

/// 描画結果を stdout へ書き出す。`print!` 系は書き込みに失敗すると panic するため、
/// `ai-usage --json | head` のように読み手が先に pipe を閉じた場合も含めて、
/// 失敗を呼び出し元へ返す(`run_cli` が broken pipe を正常終了として扱う)。
pub fn write_stdout(text: &str) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    stdout.write_all(text.as_bytes())?;
    stdout.flush()
}

// ===== JSON 出力 =============================================================

/// CliReport を SortKey に従って並び替えてシリアライズする。元の `CliReport` を
/// clone せずに参照のみで並べ替えるため、`accounts` を `Vec<&CliAccount>` に
/// 差し替えた `OrderedReport` ラッパーを 1 回限りのシリアライズで使う。
pub fn json(report: &CliReport, sort: SortKey) -> io::Result<()> {
    #[derive(Serialize)]
    struct OrderedReport<'a> {
        generated_at: &'a str,
        accounts: Vec<&'a CliAccount>,
    }
    let now = Utc::now();
    // JSON は table と同じく SortKey::Provider のときは入力順を維持する。
    let accounts = sort::sorted_refs(&report.accounts, sort, now, None);
    let out = OrderedReport {
        generated_at: &report.generated_at,
        accounts,
    };
    let text = serde_json::to_string_pretty(&out)?;
    write_stdout(&format!("{text}\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_usage_fills_the_slot_and_never_looks_like_a_bar() {
        // TUI の 12 セルのバー + 2 + `--%` の 4 桁、statusline の 8 / 16 セル + 1 + 4 桁。
        for slot in [18, 13, 21] {
            let text = unknown_usage(slot);
            assert_eq!(text.len(), slot, "{text:?}");
            assert!(text.starts_with("usage unknown"), "{text:?}");
        }
        // 狭い欄では縮めるが、幅は保つ。
        assert_eq!(unknown_usage(11), "unknown    ");
        // 欄より長い文字は切り詰めない (表示が欠けて読めなくなるより、はみ出す方がまし)。
        assert_eq!(unknown_usage(3), "unknown");
        for slot in [3, 11, 13, 18] {
            let text = unknown_usage(slot);
            assert!(!text.contains('░') && !text.contains('%'), "{text:?}");
        }
    }

    #[test]
    fn old_limit_observation_disappears_from_cached_views() {
        let now = parse_utc("2026-10-10T12:00:00Z").unwrap();
        let mut observation = LimitObservationOut {
            model: "grok-test".into(),
            observed_at: "2026-10-10T11:55:00Z".into(),
            used_tokens: 120,
            limit_tokens: 100,
        };
        assert_eq!(
            limit_observation_age(&observation, now).as_deref(),
            Some("5m")
        );
        observation.observed_at = "2026-10-09T11:55:00Z".into();
        assert!(limit_observation_age(&observation, now).is_none());
        observation.observed_at = "2026-10-10T12:01:00Z".into();
        assert!(limit_observation_age(&observation, now).is_none());
    }

    #[test]
    fn display_name_uses_label_first() {
        // ラベルが空でなければラベルが最優先される。
        let n = display_name(Some("work"), Some("a@b.test"), Some("c@d.test"), "Work");
        assert_eq!(n, "work");
    }

    #[test]
    fn display_name_falls_back_to_email_username() {
        // ラベル無し → 行メール(プロバイダ側のメール) → username 部のみ。
        let n = display_name(None, Some("alice@example.com"), None, "Work");
        assert_eq!(n, "alice");
    }

    #[test]
    fn display_name_falls_back_to_profile_email() {
        // 行メール無し → プロファイルメール。
        let n = display_name(None, None, Some("bob@example.com"), "Work");
        assert_eq!(n, "bob");
    }

    #[test]
    fn display_name_skips_unusable_provider_email() {
        // provider 応答の空値や不正な形式が、有効な profile email を遮らない。
        let empty = display_name(None, Some(""), Some("bob@example.com"), "Work");
        assert_eq!(empty, "bob");
        let missing_local = display_name(
            None,
            Some("@example.com"),
            Some("carol@example.com"),
            "Work",
        );
        assert_eq!(missing_local, "carol");
        for malformed in ["carol", "carol@", "carol@@example.com"] {
            assert_eq!(
                preferred_email(Some(malformed), Some("dave@example.com")),
                Some("dave@example.com")
            );
        }
        assert_eq!(
            preferred_email(Some("  "), Some("dave@example.com")),
            Some("dave@example.com")
        );
    }

    #[test]
    fn display_name_falls_back_to_profile_name() {
        // どれも使えなければプロファイル名(@ 区切りで空になる場合も含む)。
        let n = display_name(None, Some("@example.com"), None, "Work");
        assert_eq!(n, "Work");
        let n = display_name(None, None, None, "Home");
        assert_eq!(n, "Home");
    }

    #[test]
    fn display_name_ignores_empty_label() {
        // 空文字ラベルは無視してフォールバックへ。
        let n = display_name(Some(""), Some("carol@example.com"), None, "Work");
        assert_eq!(n, "carol");
    }

    #[test]
    fn active_row_profile_match_targets_claude_by_default() {
        // プロファイル名一致 + provider 指定なし → Claude 行のみアクティブ。
        let t = ActiveTarget {
            email: None,
            profile: Some("Work".into()),
            provider: None,
        };
        let (m, r) = is_active_row(&t, Provider::Claude, "work", None);
        assert!(m);
        assert_eq!(r, "profile_match_claude");
        let (m, r) = is_active_row(&t, Provider::Codex, "work", None);
        assert!(!m);
        assert_eq!(r, "provider_not_claude");
    }

    #[test]
    fn active_row_profile_with_provider_pins_row() {
        // profile + provider 指定で対応する行のみアクティブ。
        let t = ActiveTarget {
            email: None,
            profile: Some("Work".into()),
            provider: Some(Provider::Codex),
        };
        assert_eq!(
            is_active_row(&t, Provider::Codex, "Work", None),
            (true, "profile_provider_match")
        );
        assert_eq!(
            is_active_row(&t, Provider::Claude, "Work", None),
            (false, "provider_mismatch")
        );
        assert_eq!(
            is_active_row(&t, Provider::Codex, "Home", None),
            (false, "profile_mismatch")
        );
    }

    #[test]
    fn active_row_email_targets_claude_only() {
        // email 指定は Claude 行のみマッチ対象。
        let t = ActiveTarget {
            email: Some("alice@example.com".into()),
            profile: None,
            provider: None,
        };
        assert_eq!(
            is_active_row(&t, Provider::Claude, "Work", Some("ALICE@example.com")),
            (true, "email_match")
        );
        assert_eq!(
            is_active_row(&t, Provider::Claude, "Work", Some("bob@example.com")),
            (false, "email_mismatch")
        );
        assert_eq!(
            is_active_row(&t, Provider::Claude, "Work", None),
            (false, "no_row_email")
        );
        assert_eq!(
            is_active_row(&t, Provider::Codex, "Work", Some("alice@example.com")),
            (false, "provider_not_claude")
        );
    }

    #[test]
    fn active_row_no_target() {
        let t = ActiveTarget {
            email: None,
            profile: None,
            provider: None,
        };
        assert_eq!(
            is_active_row(&t, Provider::Claude, "Work", None),
            (false, "no_active_target")
        );
    }

    #[test]
    fn parse_utc_accepts_rfc3339() {
        assert!(parse_utc("2026-06-15T06:28:32Z").is_some());
        assert!(parse_utc("2026-06-12T15:06:32.244+09:00").is_some());
        assert!(parse_utc("not a date").is_none());
    }

    #[test]
    fn legacy_long_window_label_by_provider() {
        // PixelLab / Grok は月次サイクル(1m)、それ以外は週次(1w)。
        assert_eq!(legacy_long_window_label(Provider::Claude), "1w");
        assert_eq!(legacy_long_window_label(Provider::Codex), "1w");
        assert_eq!(legacy_long_window_label(Provider::Antigravity), "1w");
        assert_eq!(legacy_long_window_label(Provider::PixelLab), "1m");
        assert_eq!(legacy_long_window_label(Provider::Grok), "1m");
    }

    #[test]
    fn window_label_prefers_typed_kind() {
        assert_eq!(window_label(Some(WindowKind::Daily), "5h"), "1d");
        assert_eq!(window_label(Some(WindowKind::Monthly), "1w"), "1m");
        assert_eq!(window_label(None, "1w"), "1w");
    }
}
