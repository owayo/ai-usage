//! Chrome プロファイルと CLI の OAuth 情報から、Claude / Codex / Antigravity /
//! PixelLab / Grok の利用枠とリセット時刻を表示する。

mod antigravity;
mod cache;
mod claude;
mod codex;
mod config;
mod cookies;
mod diagnostics;
mod disk;
pub mod embedding;
mod grok;
mod http;
mod jwt;
mod model;
mod pixellab;
mod profiles;
mod render;
pub mod report;
mod sort;
#[cfg(test)]
mod test_support;

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, ValueEnum};

use config::BrowserWants;
use model::{AccountReport, UsageRow};
pub use model::{Provider, ResetKind, WindowKind};
use profiles::Profile;
// render 層と共有する(`use crate::SortKey`)ため、クレートルートに再エクスポートする。
pub use sort::SortKey;

#[derive(Parser)]
#[command(
    name = "ai-usage",
    version,
    about = "Show Claude, Codex, Antigravity, PixelLab, and Grok usage limits"
)]
struct Cli {
    /// 対象を指定した Chrome profile 表示名に絞る(例: -p Work,Home)
    #[arg(short, long, value_delimiter = ',')]
    profile: Vec<String>,

    /// 対象を単一 provider に絞る
    #[arg(long, value_enum)]
    only: Option<ProviderArg>,

    /// table ではなく JSON を出力する
    #[arg(long)]
    json: bool,

    /// 対話式の端末画面で利用枠を表示する
    #[arg(long, conflicts_with_all = ["json", "statusline"])]
    tui: bool,

    /// `--tui` の最下部にディスク使用量を表示しない(config の `[tui] disk` より優先)
    #[arg(long)]
    no_disk: bool,

    /// この Mac のディスク容量を、利用枠とは別に出力して終了する。
    /// 1 ボリューム 1 行で、`--json` なら JSON。
    /// Chrome・Keychain・ネットワーク・共有キャッシュには触れず、使用量向けの指定は無視する。
    #[arg(
        long,
        conflicts_with_all = ["tui", "statusline", "input", "list_profiles", "init_config"]
    )]
    disk: bool,

    /// `--disk` で読むボリュームのマウントポイント。繰り返し指定でき、`/` は起動ディスク。
    /// 指定すると config の `[tui] disk_mounts` は読まず、指定したものだけを指定した順に出す。
    #[arg(
        long,
        value_name = "PATH",
        requires = "disk",
        value_parser = clap::builder::NonEmptyStringValueParser::new()
    )]
    mount: Vec<String>,

    /// compact な colored statusline を出力する(1 account 1 行)
    #[arg(long)]
    statusline: bool,

    /// statusline の provider ラベルを brand-logo glyph に置き換える
    /// (BrandLogos font が必要。github.com/owayo/brand-logo-font を参照)
    #[arg(long)]
    logos: bool,

    /// `--statusline` / `--tui` と併用し、network fetch の代わりにこの JSON file
    /// (cached `--json` output)から account を読む。statusline の高速描画で使う
    /// (`--statusline` / `--tui` なしでは無視され、通常どおり fetch する)。
    #[arg(long, value_name = "PATH")]
    input: Option<PathBuf>,

    /// 共有キャッシュを使う秒数(既定120秒)。0でも同時取得は1つにまとめる。
    #[arg(long, value_name = "SECONDS", default_value_t = 120)]
    cache_ttl: u64,

    /// キャッシュの期限を待たず再取得する。同時に要求された更新は共有する。
    #[arg(long)]
    refresh: bool,

    /// statusline で active として highlight する account email
    /// (default: CLAUDE_CONFIG_DIR/.claude.json から読む)
    #[arg(long, value_name = "EMAIL")]
    active_email: Option<String>,

    /// statusline でこの profile 名に一致する account を active として highlight する
    /// `accounts[].profile` に対して case-insensitive に照合し、--active-email と
    /// .claude.json fallback より優先する。ログイン email ではなく profile で
    /// account を指定する tool 向け。
    #[arg(long, value_name = "NAME")]
    active_profile: Option<String>,

    /// statusline の --active-profile と併用し、highlight 対象をこの provider 行に限定する
    /// 未指定なら一致 profile の Claude 行を highlight する。
    #[arg(long, value_enum)]
    active_provider: Option<ProviderArg>,

    /// ANSI color を無効化する
    #[arg(long)]
    no_color: bool,

    /// ~/.config/ai-usage/config.toml の代わりにこの config file を使う
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,

    /// 現在 signed-in 済みの profile から starter config を生成して終了する
    #[arg(long)]
    init_config: bool,

    /// 検出した Chrome profile を一覧表示して終了する
    #[arg(long)]
    list_profiles: bool,

    /// statusline の active account 解決結果と行ごとの match 判定を stderr に出す
    /// (stdout は汚さない)。行が active になる/ならない理由の診断用。
    #[arg(long)]
    debug: bool,

    /// statusline の gauge 幅を狭い pane 向けに半分にする(16 ではなく 8)
    /// `--statusline` rendering にのみ影響する。
    #[arg(long)]
    compact: bool,

    /// statusline の長期枠 countdown 後に、local time の絶対リセット時刻
    /// `(MM/DD 曜 HH:MM)` を付ける。`--statusline` rendering にのみ影響する。
    #[arg(long)]
    reset_at: bool,

    /// statusline に Claude Fable の週間使用率とリセットまでの時間を追加する。
    #[arg(long)]
    statusline_fable: bool,

    /// 行の並び順。省略時は `--tui` が `weekly-reset`、それ以外は `provider`。
    /// `provider` はプロバイダ順 (table / JSON / TUI は取得順、statusline は Claude → Codex → …)。
    /// `weekly-usage` は長期枠の使用率が高い順、`weekly-reset` は長期枠のリセット
    /// 時刻が近い順(オプション名は互換性のため維持)。データ無し/取得失敗の行は常に末尾。
    /// 指定した値は table / JSON / statusline / TUI のすべてで優先する。
    #[arg(long, value_enum)]
    sort: Option<SortKey>,

    /// `--statusline` 描画時に隠す provider(comma-separated: claude,codex,antigravity,
    /// pixellab,grok)。fetch と `--json` / table には影響しない。指定すると config の
    /// `[statusline] hide` を上書きする。
    #[arg(long, value_delimiter = ',', value_name = "PROVIDERS")]
    statusline_hide: Vec<ProviderArg>,
}

impl Cli {
    /// 行の並び順。`--sort` を省いた TUI は、statusline の呼び出し (`--sort weekly-reset`) と
    /// 同じく長期枠の期限が近い順にする。ほかのモードの省略時は `provider` のまま変えない。
    /// table / JSON は外部のツールが行の順に依存しうるし、statusline は呼び出し側が順を明示する。
    fn sort_key(&self) -> SortKey {
        self.sort.unwrap_or(if self.tui {
            SortKey::WeeklyReset
        } else {
            SortKey::Provider
        })
    }
}

#[derive(ValueEnum, Clone, Copy)]
enum ProviderArg {
    Claude,
    Codex,
    Antigravity,
    Pixellab,
    Grok,
}

impl ProviderArg {
    fn to_provider(self) -> Provider {
        match self {
            ProviderArg::Claude => Provider::Claude,
            ProviderArg::Codex => Provider::Codex,
            ProviderArg::Antigravity => Provider::Antigravity,
            ProviderArg::Pixellab => Provider::PixelLab,
            ProviderArg::Grok => Provider::Grok,
        }
    }
}

/// provider と認証材料を 1 つの enum に閉じ込める。provider/auth を別々に保持して
/// 実行時に不整合を検出するのではなく、不正な組み合わせ自体を表現不能にする。
enum FetchSpec {
    Claude(Arc<ChromeCredentials>),
    Codex(Arc<ChromeCredentials>),
    PixelLab(Arc<ChromeCredentials>),
    Antigravity(Option<config::AntigravityCfg>),
    Grok(Option<config::GrokCfg>),
}

impl FetchSpec {
    fn provider(&self) -> Provider {
        match self {
            FetchSpec::Claude(_) => Provider::Claude,
            FetchSpec::Codex(_) => Provider::Codex,
            FetchSpec::PixelLab(_) => Provider::PixelLab,
            FetchSpec::Antigravity(_) => Provider::Antigravity,
            FetchSpec::Grok(_) => Provider::Grok,
        }
    }

    async fn fetch(&self, clients: &http::Clients) -> Result<Vec<UsageRow>> {
        match self {
            FetchSpec::Claude(source) => {
                let cookies = &source.load()?.claude;
                anyhow::ensure!(
                    claude::has_session(cookies),
                    "not signed in to claude.ai in this profile"
                );
                claude::fetch(&clients.browser, cookies).await
            }
            FetchSpec::Codex(source) => {
                let cookies = &source.load()?.chatgpt;
                anyhow::ensure!(
                    codex::has_session(cookies),
                    "not signed in to chatgpt.com in this profile"
                );
                codex::fetch(&clients.browser, cookies).await
            }
            FetchSpec::PixelLab(source) => {
                let cookies = &source.load()?.pixellab;
                anyhow::ensure!(
                    pixellab::has_session(cookies),
                    "not signed in to pixellab.ai in this profile"
                );
                pixellab::fetch(&clients.browser, cookies).await
            }
            FetchSpec::Antigravity(cfg) => antigravity::fetch(&clients.api, cfg.as_ref()).await,
            // cli-chat-proxy.grok.com は Cloudflare 前面にあるが、`Authorization: Bearer` だけで
            // 通ることを実測で確認済み。Cookie 系プロバイダとは違って Chrome fingerprint は不要
            // なため、Antigravity と同じ plain `api` client を使う。
            FetchSpec::Grok(cfg) => grok::fetch(&clients.api, cfg.as_ref()).await,
        }
    }
}

type ChromeKey = Arc<OnceLock<std::result::Result<[u8; 16], String>>>;

/// Keychain はキャッシュミス時だけ参照し、鍵と各プロファイルの復号結果を1回だけ読む。
#[derive(Default)]
struct ChromeCredentials {
    db: PathBuf,
    key: ChromeKey,
    cookies: OnceLock<std::result::Result<cookies::ProfileCookies, String>>,
}

impl ChromeCredentials {
    fn load(&self) -> Result<&cookies::ProfileCookies> {
        self.cookies
            .get_or_init(|| {
                let key = self.key.get_or_init(|| {
                    cookies::safe_storage_key("Chrome Safe Storage")
                        .map(|password| cookies::derive_key(&password))
                        .map_err(|error| format!("{error:#}"))
                });
                match key {
                    Ok(key) => cookies::load(&self.db, key).map_err(|error| format!("{error:#}")),
                    Err(error) => Err(error.clone()),
                }
            })
            .as_ref()
            .map_err(|error| anyhow::Error::new(cache::CredentialError(error.clone())))
    }
}

/// fetch 結果の AccountReport 行に引き継ぐ job のメタデータ。auth と分離することで、
/// JoinSet の受け渡しをタプルのバラ撒きではなく構造体で行う。
struct JobMeta {
    profile_name: String,
    profile_email: Option<String>,
    label: Option<String>,
}

impl JobMeta {
    /// fetch 成功行 1 件を AccountReport にする。1 job が複数行(Antigravity の
    /// model group)を返すため、メタは行ごとに clone する。
    fn report_for(&self, provider: Provider, row: UsageRow) -> AccountReport {
        AccountReport {
            profile_name: self.profile_name.clone(),
            profile_email: self.profile_email.clone(),
            label: self.label.clone(),
            provider,
            group_label: row.group_label,
            usage: Ok(row.usage),
        }
    }

    /// fetch 失敗を error 行 1 件にする(メタは move で消費)。
    fn error_report(self, provider: Provider, e: anyhow::Error) -> AccountReport {
        AccountReport {
            profile_name: self.profile_name,
            profile_email: self.profile_email,
            label: self.label,
            provider,
            group_label: None,
            usage: Err(e),
        }
    }
}

struct Job {
    meta: JobMeta,
    fetch: FetchSpec,
    cache_key: String,
    fingerprint: String,
}

impl Job {
    /// Chrome profile の表示メタデータと認証材料を 1 job にまとめる。
    fn chrome(
        target: &Target,
        fetch: FetchSpec,
        source: &std::path::Path,
        fingerprint: String,
    ) -> Self {
        let cache_key = cache::key(fetch.provider(), source);
        Self {
            cache_key,
            fingerprint,
            meta: JobMeta {
                profile_name: target.profile.name.clone(),
                profile_email: target.profile.email.clone(),
                label: target.label.clone(),
            },
            fetch,
        }
    }

    /// Chrome profile に属さない OAuth account 用の job を作る。
    fn oauth(profile_name: &str, label: Option<String>, fetch: FetchSpec) -> Self {
        let source = match &fetch {
            FetchSpec::Antigravity(cfg) => antigravity::token_path(cfg.as_ref())
                .or_else(|| dirs::home_dir().map(|home| home.join(".gemini"))),
            FetchSpec::Grok(cfg) => grok::auth_path(cfg.as_ref()),
            _ => unreachable!("OAuth job requires an OAuth fetch"),
        };
        let cache_key = cache::key(
            fetch.provider(),
            source.as_deref().unwrap_or(std::path::Path::new(".")),
        );
        let mut fingerprint = source
            .as_deref()
            .map(cache::file_fingerprint)
            .unwrap_or_default();
        // `token_path` を指定すると `agy` を使わない。`agy` は別のアカウントかもしれないので、同じ
        // ファイルを指していても、指定の前後で結果を使い回さない。
        if matches!(&fetch, FetchSpec::Antigravity(Some(cfg)) if cfg.token_path.is_some()) {
            fingerprint.push_str(":token_path");
        }
        Self {
            cache_key,
            fingerprint,
            meta: JobMeta {
                profile_name: profile_name.to_string(),
                profile_email: None,
                label,
            },
            fetch,
        }
    }
}

/// 表示対象として解決済みの Chrome profile。label と表示 provider を持つ。
struct Target {
    profile: Profile,
    label: Option<String>,
    wants: BrowserWants,
}

/// 1 job(retry 込み)の全体 deadline。個々のリクエストは http.rs の
/// REQUEST_TIMEOUT で切れるが、retry × backoff の積み上げでも合計がここを
/// 超えないよう上限を張る。超過した job はその行だけ error 表示になり、
/// 他 provider の結果はそのまま出る。
const JOB_DEADLINE: Duration = Duration::from_secs(20);

/// 失敗した取得をやり直すまでの待ち時間。要素数がやり直す回数の上限になる。
const RETRY_BACKOFF: [Duration; 3] = [
    Duration::from_millis(600),
    Duration::from_millis(1500),
    Duration::from_millis(2800),
];

/// transport error / 429 / 5xx / Cloudflare challenge のみ backoff 付きで retry する。
/// 認証不正や parse error は待っても回復しないため即座に返す。
async fn fetch_with_retry<T, F>(backoff: &[Duration], mut fetch: impl FnMut() -> F) -> Result<T>
where
    F: Future<Output = Result<T>>,
{
    let mut waits = backoff.iter();
    loop {
        match fetch().await {
            Err(error) if http::is_retryable(&error) => match waits.next() {
                Some(wait) => tokio::time::sleep(*wait).await,
                None => return Err(error),
            },
            result => return result,
        }
    }
}

/// 必要な Chrome profile だけ Cookie を読み、signed-in provider の job を組み立てる。
fn chrome_jobs(
    root: &std::path::Path,
    targets: &[Target],
    key: &ChromeKey,
    diagnostics: &diagnostics::Diagnostics,
) -> Result<Vec<Job>> {
    let mut jobs = Vec::new();
    let mut credentials_by_source = HashMap::new();
    let mut skipped_profiles = HashSet::new();
    for target in targets {
        if !target.wants.any() || skipped_profiles.contains(&target.profile.dir) {
            continue;
        }
        let db = match profiles::cookies_db(root, &target.profile.dir) {
            Ok(Some(db)) => db,
            Ok(None) => continue,
            Err(error) => {
                diagnostics.warn(format!(
                    "ai-usage: skipping Chrome profile {}: {error:#}",
                    target.profile.name
                ));
                skipped_profiles.insert(target.profile.dir.clone());
                continue;
            }
        };
        let fingerprints = match cookies::session_fingerprints(&db)
            .with_context(|| format!("reading Chrome cookie store {}", db.display()))
        {
            Ok(fingerprints) => fingerprints,
            Err(error) => {
                diagnostics.warn(format!(
                    "ai-usage: skipping Chrome profile {}: {error:#}",
                    target.profile.name
                ));
                skipped_profiles.insert(target.profile.dir.clone());
                continue;
            }
        };
        let credentials =
            Arc::clone(credentials_by_source.entry(db.clone()).or_insert_with(|| {
                Arc::new(ChromeCredentials {
                    db: db.clone(),
                    key: Arc::clone(key),
                    ..ChromeCredentials::default()
                })
            }));
        let [claude_fingerprint, codex_fingerprint, pixellab_fingerprint] = fingerprints;
        if let Some(fingerprint) = claude_fingerprint.filter(|_| target.wants.claude) {
            jobs.push(Job::chrome(
                target,
                FetchSpec::Claude(Arc::clone(&credentials)),
                &db,
                fingerprint,
            ));
        }
        if let Some(fingerprint) = codex_fingerprint.filter(|_| target.wants.codex) {
            jobs.push(Job::chrome(
                target,
                FetchSpec::Codex(Arc::clone(&credentials)),
                &db,
                fingerprint,
            ));
        }
        if let Some(fingerprint) = pixellab_fingerprint.filter(|_| target.wants.pixellab) {
            jobs.push(Job::chrome(
                target,
                FetchSpec::PixelLab(credentials),
                &db,
                fingerprint,
            ));
        }
    }
    Ok(jobs)
}

/// Chrome 由来の job 取得失敗を、OAuth provider の有無で「縮退」と「致命的」に振り分ける。
///
/// Keychain の許可ダイアログを拒否した場合など、Cookie 復号鍵が取れないと `chrome_jobs`
/// 全体が失敗する。これをそのまま伝播させると、Chrome と無関係な Antigravity / Grok の
/// 行まで消える。Chrome profile の検出失敗を `run()` で縮退させているのと同じ方針で、
/// OAuth provider が取得対象に残っているなら Chrome 行だけを諦めて続行する。
/// 取得対象が Chrome だけのときは、原因の分かる元のエラー(「Keychain のダイアログを
/// 承認して再実行」)をそのまま返す。
fn chrome_jobs_or_degrade(
    jobs: Result<Vec<Job>>,
    has_oauth_targets: bool,
    diagnostics: &diagnostics::Diagnostics,
) -> Result<Vec<Job>> {
    match jobs {
        Ok(jobs) => Ok(jobs),
        Err(error) if has_oauth_targets => {
            diagnostics.warn(format!("ai-usage: skipping Chrome profiles: {error:#}"));
            Ok(Vec::new())
        }
        Err(error) => Err(error),
    }
}

/// job を並行実行し、完了順ではなく入力順に AccountReport を返す。
async fn run_jobs(
    clients: http::Clients,
    jobs: Vec<Job>,
    cache: cache::Cache,
) -> Vec<AccountReport> {
    let mut set = tokio::task::JoinSet::new();
    for (idx, job) in jobs.into_iter().enumerate() {
        let clients = clients.clone();
        let cache = cache.clone();
        set.spawn(async move {
            let provider = job.fetch.provider();
            let rows = cache
                .fetch(&job.cache_key, &job.fingerprint, async {
                    if idx > 0 {
                        tokio::time::sleep(Duration::from_millis(150 * idx as u64)).await;
                    }
                    let fetch = fetch_with_retry(&RETRY_BACKOFF, || job.fetch.fetch(&clients));
                    match tokio::time::timeout(JOB_DEADLINE, fetch).await {
                        Ok(rows) => rows,
                        Err(_) => Err(anyhow::anyhow!(
                            "fetch timed out after {}s (including retries)",
                            JOB_DEADLINE.as_secs()
                        )),
                    }
                })
                .await;
            (idx, provider, job.meta, rows)
        });
    }

    // fetch 成功時は 1 行以上(Antigravity は model group ごと)、失敗時は error 行を
    // 1 行返す。job 順は維持する。
    let mut results: Vec<(usize, AccountReport)> = Vec::new();
    while let Some(joined) = set.join_next().await {
        let (idx, provider, meta, rows) = match joined {
            Ok(result) => result,
            Err(error) => {
                cache
                    .diagnostics
                    .warn(format!("ai-usage: fetch task failed: {error}"));
                continue;
            }
        };
        match rows {
            Ok(rows) => {
                results.extend(
                    rows.into_iter()
                        .map(|row| (idx, meta.report_for(provider, row))),
                );
            }
            Err(error) => results.push((idx, meta.error_report(provider, error))),
        }
    }
    results.sort_by_key(|(idx, _)| *idx);
    results.into_iter().map(|(_, report)| report).collect()
}

/// 対象 profile の Cookie を復号し、signed-in 済み account を並行 fetch する。
/// 結果は入力順を維持する。
async fn fetch_reports(
    root: &std::path::Path,
    targets: &[Target],
    want_antigravity: bool,
    antigravity_cfg: Option<&config::AntigravityCfg>,
    want_grok: bool,
    grok_cfg: Option<&config::GrokCfg>,
    cache: &cache::Cache,
) -> Result<Vec<AccountReport>> {
    let cache = cache.request();
    let clients = http::clients()?;
    let key = ChromeKey::default();
    // Chrome Cookie job(Claude/Codex/PixelLab)。必要な場合だけ Keychain に触るため、
    // `--only antigravity` では prompt 自体を避けられる。
    let mut jobs = chrome_jobs_or_degrade(
        chrome_jobs(root, targets, &key, &cache.diagnostics),
        want_antigravity || want_grok,
        &cache.diagnostics,
    )?;

    // Antigravity job は Chrome profile に紐づかない単一 OAuth/local account。
    if want_antigravity {
        jobs.push(Job::oauth(
            "Antigravity",
            antigravity_cfg.and_then(|config| config.label.clone()),
            FetchSpec::Antigravity(antigravity_cfg.cloned()),
        ));
    }

    // Grok job も Antigravity と同じく Chrome profile と独立した OAuth account。
    if want_grok {
        jobs.push(Job::oauth(
            "Grok",
            grok_cfg.and_then(|config| config.label.clone()),
            FetchSpec::Grok(grok_cfg.cloned()),
        ));
    }

    if jobs.is_empty() {
        bail!(
            "No signed-in Claude/Codex/PixelLab sessions or Antigravity/Grok token found. Sign in \
             via Chrome, open Antigravity, run `agy` / `grok login`, or adjust --profile / --only / your config. \
             (Try --list-profiles.)"
        );
    }

    let mut reports = run_jobs(clients, jobs, cache.clone()).await;
    if let Some(Err(error)) = key.get() {
        chrome_jobs_or_degrade(
            Err(anyhow::anyhow!("{error}")),
            want_antigravity || want_grok,
            &cache.diagnostics,
        )?;
        reports.retain(|report| matches!(report.provider, Provider::Antigravity | Provider::Grok));
    }
    Ok(reports)
}

/// Claude Code 設定 file の path。`$CLAUDE_CONFIG_DIR/.claude.json`、未設定なら
/// home 直下の `~/.claude.json`。
fn claude_config_path() -> PathBuf {
    resolve_claude_config_path(std::env::var_os("CLAUDE_CONFIG_DIR"), dirs::home_dir())
}

/// `claude_config_path` の解決規則。環境に触れずテストできるよう入力を引数で受ける。
///
/// 空文字の `CLAUDE_CONFIG_DIR` は未設定と同じ扱いにする。Unix の environ は `FOO=` を
/// 「値が空の存在する変数」として持つため、`export CLAUDE_CONFIG_DIR="$未定義変数"` を
/// 書いた shell から起動すると `var_os` が `Some("")` を返し、join の結果が相対 path
/// `.claude.json` になって cwd 直下の無関係な file を読んでしまう
/// (`profiles.rs` / `pixellab.rs` の「空文字は未設定」と規約を揃える)。
fn resolve_claude_config_path(env_dir: Option<OsString>, home: Option<PathBuf>) -> PathBuf {
    env_dir
        .filter(|d| !d.is_empty())
        .map(|d| PathBuf::from(d).join(".claude.json"))
        .unwrap_or_else(|| home.unwrap_or_default().join(".claude.json"))
}

/// Claude Code 設定 file から signed-in account email(`oauthAccount.emailAddress`)を読む。
/// file がない、parse できない、一部 auth method のように field 自体がない場合は `None`。
fn read_claude_email(path: &std::path::Path) -> Option<String> {
    let data = std::fs::read_to_string(path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&data).ok()?;
    v.pointer("/oauthAccount/emailAddress")
        .and_then(|e| e.as_str())
        .map(str::to_string)
}

/// この session が signed-in している account email(active row highlight 用)。
fn active_claude_email() -> Option<String> {
    read_claude_email(&claude_config_path())
}

/// highlight 対象 account を解決する。`--active-profile`(必要なら `--active-provider` で
/// provider を限定)が最優先で、profile 名で照合する。未指定なら email chain
/// (`--active-email` → config → `.claude.json`)に fallback し、一致する Claude 行を
/// highlight する。`--debug` では判定を JSONL で stderr に出す。
fn active_target(cli: &Cli, cfg: &config::Config) -> Option<render::ActiveTarget> {
    if let Some(profile) = cli.active_profile.clone() {
        let provider = cli.active_provider.map(ProviderArg::to_provider);
        if cli.debug {
            eprintln!(
                "{}",
                serde_json::json!({
                    "event": "active",
                    "source": "active_profile_flag",
                    "profile": profile,
                    "provider": provider.map(|p| p.label()),
                })
            );
        }
        return Some(render::ActiveTarget {
            email: None,
            profile: Some(profile),
            provider,
        });
    }
    let (email, source, path) = resolve_active_email(cli, cfg);
    if cli.debug {
        eprintln!(
            "{}",
            serde_json::json!({
                "event": "active",
                "source": source,
                "path": path,
                "email": email,
            })
        );
    }
    email.map(|e| render::ActiveTarget {
        email: Some(e),
        profile: None,
        provider: None,
    })
}

/// email base の active 解決 chain。`--debug` 用に、選ばれた email と source
/// (参照した場合は `.claude.json` path)を返す。
fn resolve_active_email(
    cli: &Cli,
    cfg: &config::Config,
) -> (Option<String>, &'static str, Option<String>) {
    if let Some(e) = cli.active_email.clone() {
        return (Some(e), "active_email_flag", None);
    }
    if let Some(e) = cfg.active_email.clone() {
        return (Some(e), "config", None);
    }
    let path = claude_config_path();
    let email = read_claude_email(&path);
    (
        email,
        "claude_config",
        Some(path.to_string_lossy().into_owned()),
    )
}

fn color_enabled(no_color_flag: bool) -> bool {
    resolve_color_enabled(
        no_color_flag,
        std::env::var_os("NO_COLOR"),
        std::env::var("TERM").ok(),
    )
}

/// `color_enabled` の判定規則。環境に触れずテストできるよう入力を引数で受ける。
///
/// NO_COLOR の仕様(no-color.org)は「存在し、かつ空文字列でない」ときだけ無効化と
/// 定める。`is_some()` だけで見ると `export NO_COLOR="$未定義変数"` のような空値でも
/// 色が落ちるため、明示的に空文字を除外する。
fn resolve_color_enabled(
    no_color_flag: bool,
    no_color: Option<OsString>,
    term: Option<String>,
) -> bool {
    if no_color_flag || no_color.is_some_and(|v| !v.is_empty()) {
        return false;
    }
    term.map(|t| t != "dumb").unwrap_or(true)
}

/// TOML の basic string としてシリアライズした文字列を返す(クオート込み)。
/// プロファイル名やラベルが `"` や `\` を含んでも生成された TOML が壊れないよう、
/// すべての値出力でこれを通す。
fn toml_str(s: &str) -> String {
    toml::Value::String(s.to_string()).to_string()
}

/// 現在 signed-in 済みの profile から starter `config.toml` を組み立てる。
/// Cookie の存在だけで判定し、network や Keychain は使わない。
fn generate_config(root: &std::path::Path, all: &[Profile]) -> Result<String> {
    let mut out = String::from(
        "# `ai-usage --init-config` で生成しました。自由に編集できます。\n\
         # 並び替え、不要 profile の削除、label の変更を自由に行えます。\n\n",
    );
    if let Some(active) = active_claude_email() {
        out += &format!("active_email = {}\n\n", toml_str(&active));
    }
    for p in all {
        let Some(db) = profiles::cookies_db(root, &p.dir)
            .with_context(|| format!("checking Chrome profile {}", p.name))?
        else {
            continue;
        };
        let sessions = cookies::detect_sessions(&db);
        if !sessions.claude && !sessions.codex && !sessions.pixellab {
            continue;
        }
        let email = p.email.as_deref().unwrap_or("");
        let label = email
            .split('@')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(&p.name);
        out += "[[profiles]]\n";
        out += &format!("match = {}", toml_str(profile_matcher(p, all)));
        if !email.is_empty() {
            out += &format!("   # {email}");
        }
        out += "\n";
        out += &format!("label = {}\n", toml_str(label));
        // 検出された provider の subset だけ出す。全 provider 揃っているときは省略。
        let all_wanted = sessions.claude && sessions.codex && sessions.pixellab;
        if !all_wanted {
            let mut wanted: Vec<&str> = Vec::new();
            if sessions.claude {
                wanted.push("claude");
            }
            if sessions.codex {
                wanted.push("codex");
            }
            if sessions.pixellab {
                wanted.push("pixellab");
            }
            let items: Vec<String> = wanted.iter().map(|s| toml_str(s)).collect();
            out += &format!("providers = [{}]\n", items.join(", "));
        }
        out += "\n";
    }
    out += "# 全表示モードから除外し、取得も省くプロバイダ。--only で一時的に表示できます。\n";
    out += "# [providers]\n# exclude = [\"antigravity\"]\n";
    Ok(out)
}

/// 表示名が別のプロファイル名やディレクトリ名と衝突するときは、一意なディレクトリ名を使う。
fn profile_matcher<'a>(profile: &'a Profile, all: &[Profile]) -> &'a str {
    if all.iter().any(|other| {
        other.dir != profile.dir
            && (other.name.eq_ignore_ascii_case(&profile.name)
                || other.dir.eq_ignore_ascii_case(&profile.name))
    }) {
        &profile.dir
    } else {
        &profile.name
    }
}

/// `--only` で選んだ provider を Chrome 系 provider の選択に直す。Antigravity / Grok は
/// Chrome Cookie を使わない(別経路で取得する)ため、どの Chrome provider も選ばない。
fn only_wants(only: ProviderArg) -> BrowserWants {
    let none = BrowserWants::none();
    match only {
        ProviderArg::Claude => BrowserWants {
            claude: true,
            ..none
        },
        ProviderArg::Codex => BrowserWants {
            codex: true,
            ..none
        },
        ProviderArg::Pixellab => BrowserWants {
            pixellab: true,
            ..none
        },
        ProviderArg::Antigravity | ProviderArg::Grok => none,
    }
}

/// config 行の無い profile に表示する provider。global `--only` があればその provider だけ、
/// 無ければ Chrome provider の全て。
fn resolve_wants(cli: &Cli) -> BrowserWants {
    cli.only.map_or(BrowserWants::all(), only_wants)
}

/// config の各 `[[profiles]]` 行を検出済み profile に割り当て、`(行, all の添字)` を config 順に
/// 返す。ディレクトリ名の一致を優先し、表示名の一致はまだ割り当てていない profile を優先する
/// (表示名が重複しても、別々の行を同じ profile にまとめない)。一致する profile の無い行は落とす。
fn bind_config_rows<'a>(
    all: &[Profile],
    cfg: &'a config::Config,
) -> Vec<(&'a config::ProfileCfg, usize)> {
    let mut bound = Vec::new();
    let mut used = HashSet::new();
    for row in &cfg.profiles {
        let Some(index) = all
            .iter()
            .position(|p| p.dir.eq_ignore_ascii_case(&row.matcher))
            .or_else(|| {
                (0..all.len())
                    .find(|&i| !used.contains(&i) && row.matches(&all[i].name, &all[i].dir))
            })
            .or_else(|| all.iter().position(|p| row.matches(&p.name, &p.dir)))
        else {
            continue;
        };
        used.insert(index);
        bound.push((row, index));
    }
    bound
}

/// 割り当て済みの config 行ごとに、表示する provider を決める(戻り値は `rows` と同じ順)。
///
/// 同じ profile に複数の行があるときは、config の `providers` を先に書いた行がその provider を
/// 受け持ち、同じ Cookie で同じ provider を二重に取得しない。`--only` は受け持ちを決めた後で
/// 当てる。先に当てると全行が同じ provider を受け持つように見え、別の provider 用に書いた
/// 先頭行の label で表示されてしまう。`--only` は config の `providers` より優先するため、
/// どの行も受け持たない provider は、その profile の先頭行で表示する。
fn config_row_wants(
    rows: &[(&config::ProfileCfg, usize)],
    only: Option<ProviderArg>,
) -> Vec<BrowserWants> {
    let mut owned = HashMap::<usize, BrowserWants>::new();
    let mut wants: Vec<BrowserWants> = rows
        .iter()
        .map(|(row, profile)| {
            let owned = owned.entry(*profile).or_insert_with(BrowserWants::none);
            let mine = row.wants().without(*owned);
            *owned = owned.union(mine);
            mine
        })
        .collect();
    if let Some(only) = only.map(only_wants) {
        let mut first_rows = HashSet::new();
        for ((_, profile), wants) in rows.iter().zip(&mut wants) {
            let unowned = if first_rows.insert(*profile) {
                only.without(owned[profile])
            } else {
                BrowserWants::none()
            };
            *wants = wants.union(unowned).intersect(only);
        }
    }
    wants
}

/// 表示する profile を label / provider filter 付きで解決する。
/// 優先順は `--profile` > config `[[profiles]]` > 全 auto-discover。
fn build_targets(all: Vec<Profile>, cli: &Cli, cfg: &config::Config) -> Vec<Target> {
    let rows = bind_config_rows(&all, cfg);
    let wants = config_row_wants(&rows, cli.only);

    if !cli.profile.is_empty() {
        // --profile: discovery 順を保ち、指定 profile だけに絞る。label と providers は
        // 指定なしの実行と同じ config 行から決め、config に無い profile は既定値で表示する。
        let mut targets = Vec::new();
        for (index, profile) in all.iter().enumerate() {
            if !cli.profile.iter().any(|w| {
                w.eq_ignore_ascii_case(&profile.name) || w.eq_ignore_ascii_case(&profile.dir)
            }) {
                continue;
            }
            let mut configured = false;
            for ((row, _), wants) in rows.iter().zip(&wants).filter(|((_, i), _)| *i == index) {
                configured = true;
                if wants.any() {
                    targets.push(Target {
                        profile: profile.clone(),
                        label: row.label.clone(),
                        wants: *wants,
                    });
                }
            }
            if !configured {
                targets.push(Target {
                    profile: profile.clone(),
                    label: None,
                    wants: resolve_wants(cli),
                });
            }
        }
        targets
    } else if !cfg.profiles.is_empty() {
        // config 順: 各 [[profiles]] 行を割り当てた profile で表示する。
        rows.iter()
            .zip(wants)
            .filter(|(_, wants)| wants.any())
            .map(|((row, index), wants)| Target {
                profile: all[*index].clone(),
                label: row.label.clone(),
                wants,
            })
            .collect()
    } else {
        // auto: 検出済み profile を discovery 順ですべて使う。
        all.into_iter()
            .map(|profile| Target {
                profile,
                label: None,
                wants: resolve_wants(cli),
            })
            .collect()
    }
}

/// `--list-profiles`: 検出 profile と Cookie store の有無を出力する。
fn list_profiles(root: &std::path::Path, all: &[Profile]) -> Result<()> {
    let mut text = String::new();
    for p in all {
        let note = if profiles::cookies_db(root, &p.dir)
            .with_context(|| format!("checking Chrome profile {}", p.name))?
            .is_some()
        {
            ""
        } else {
            "  (no cookie store)"
        };
        text += &format!(
            "{:<18} dir={:<12} {}{}\n",
            p.name,
            p.dir,
            p.email.as_deref().unwrap_or(""),
            note
        );
    }
    render::write_stdout(&text)?;
    Ok(())
}

/// `--init-config`: starter config を書き込む。既に存在する場合は stdout に出す。
fn write_init_config(
    root: &std::path::Path,
    all: &[Profile],
    explicit: Option<&std::path::Path>,
) -> Result<()> {
    let text = generate_config(root, all)?;
    let path = explicit
        .map(std::path::Path::to_path_buf)
        .or_else(config::default_path);
    match path {
        Some(p) if create_config(&p, &text)? => {
            eprintln!("Wrote starter config to {}", p.display());
        }
        Some(p) => {
            eprintln!(
                "Config already exists at {} — printing a fresh one to stdout (redirect to overwrite).",
                p.display()
            );
            render::write_stdout(&text)?;
        }
        None => render::write_stdout(&text)?,
    }
    Ok(())
}

/// 既存ファイルを上書きせず、設定ファイルを排他的に新規作成する。
fn create_config(path: &std::path::Path, text: &str) -> Result<bool> {
    use std::io::Write;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    file.write_all(text.as_bytes())?;
    Ok(true)
}

/// CLI flag 群から statusline の表示オプションを組み立てる。cached / fresh 双方の
/// 描画経路で同じ引数展開を繰り返さないための共有ヘルパ。
fn statusline_opts(cli: &Cli, cfg: &config::Config) -> render::StatuslineOpts {
    render::StatuslineOpts {
        color: color_enabled(cli.no_color),
        logos: cli.logos,
        debug: cli.debug,
        compact: cli.compact,
        reset_at: cli.reset_at,
        show_fable: cli.statusline_fable,
        hide: resolve_statusline_hide(cli, cfg),
    }
}

/// `--tui` の最下部に容量を表示するボリューム。`--no-disk` は `[tui] disk` より優先する。
fn disk_targets(cli: &Cli, cfg: &config::Config) -> Vec<disk::Target> {
    let tui = cfg.tui.as_ref();
    if cli.no_disk || tui.and_then(|tui| tui.disk) == Some(false) {
        return Vec::new();
    }
    disk::targets(tui.map_or(&[], |tui| tui.disk_mounts.as_slice()))
}

/// `--disk` で読むボリューム。`--mount` があれば config を読まずにその一覧だけを使い、
/// 無ければ起動ディスクと `[tui] disk_mounts` を読む。`[tui] disk` と `--no-disk` は
/// TUI の欄の表示設定なので見ない。
fn disk_mode_targets(cli: &Cli, load_config: impl FnOnce() -> config::Config) -> Vec<disk::Target> {
    if !cli.mount.is_empty() {
        return disk::listed_targets(&cli.mount);
    }
    let cfg = load_config();
    disk::targets(
        cfg.tui
            .as_ref()
            .map_or(&[], |tui| tui.disk_mounts.as_slice()),
    )
}

/// `--disk`: ボリュームを並行して 1 回ずつ読み、`disk::OVERDUE` までに戻らなかったものは
/// 応答なしとして出力する。個々のボリュームの失敗は出力の中で示し、終了コードには反映しない。
fn print_disk(cli: &Cli) -> Result<()> {
    let targets = disk_mode_targets(cli, || config::load(cli.config.as_deref()));
    let readings = disk::snapshot(targets, disk::OVERDUE);
    if cli.json {
        render::disk_json(&readings)?;
    } else {
        render::disk_text(&readings, color_enabled(cli.no_color))?;
    }
    Ok(())
}

/// `[providers] exclude` を全表示モード共通の除外対象に解決する。
/// 明示的な `--only` は設定より優先し、その provider だけは表示する。
fn excluded_providers(cli: &Cli, cfg: &config::Config) -> Vec<model::Provider> {
    let only = cli.only.map(ProviderArg::to_provider);
    let mut excluded = Vec::new();
    if let Some(providers) = &cfg.providers {
        for provider in providers
            .exclude
            .iter()
            .filter_map(|name| parse_provider(name))
        {
            if Some(provider) != only && !excluded.contains(&provider) {
                excluded.push(provider);
            }
        }
    }
    excluded
}

/// 取得する provider が 1 つも残らないか。残らなければ Chrome も認証情報も読まずに終える。
fn excludes_every_provider(excluded: &[model::Provider]) -> bool {
    Provider::ALL
        .iter()
        .all(|provider| excluded.contains(provider))
}

fn excluded_browser_wants(excluded: &[model::Provider]) -> BrowserWants {
    BrowserWants {
        claude: excluded.contains(&model::Provider::Claude),
        codex: excluded.contains(&model::Provider::Codex),
        pixellab: excluded.contains(&model::Provider::PixelLab),
    }
}

/// config 行ごとの label と provider の受け持ちを決めた後で全体の除外を適用する。
fn filter_targets(targets: Vec<Target>, excluded: &[model::Provider]) -> Vec<Target> {
    let omitted = excluded_browser_wants(excluded);
    targets
        .into_iter()
        .filter_map(|mut target| {
            target.wants = target.wants.without(omitted);
            target.wants.any().then_some(target)
        })
        .collect()
}

/// 古い JSON キャッシュにも同じ除外を適用する。`--only` を先に解決する。
fn filter_cached_report(report: &mut report::CliReport, cli: &Cli, excluded: &[model::Provider]) {
    if let Some(only) = cli.only {
        report
            .accounts
            .retain(|account| account.provider == only.to_provider());
    }
    report
        .accounts
        .retain(|account| !excluded.contains(&account.provider));
}

/// `--statusline-hide`(CLI)と `[statusline] hide`(config)を Provider 集合に解決する。
/// CLI 指定があればそちらを最優先。未知の文字列は wrap 無しで無視する
/// (config を古い binary で読めるようにするのと同じ寛容ポリシー)。
fn resolve_statusline_hide(cli: &Cli, cfg: &config::Config) -> Vec<model::Provider> {
    if !cli.statusline_hide.is_empty() {
        return cli
            .statusline_hide
            .iter()
            .map(|p| p.to_provider())
            .collect();
    }
    let Some(sl) = cfg.statusline.as_ref() else {
        return Vec::new();
    };
    sl.hide.iter().filter_map(|s| parse_provider(s)).collect()
}

/// config で渡された provider 名文字列を Provider に解決する。case-insensitive。
fn parse_provider(s: &str) -> Option<model::Provider> {
    match s.to_ascii_lowercase().as_str() {
        "claude" => Some(model::Provider::Claude),
        "codex" => Some(model::Provider::Codex),
        "antigravity" => Some(model::Provider::Antigravity),
        "pixellab" => Some(model::Provider::PixelLab),
        "grok" => Some(model::Provider::Grok),
        _ => None,
    }
}

/// `--input` の report を読み、`--only` と除外の設定を適用する。読み込み・解析の失敗は、
/// 正常なアカウント 0 件と区別できるよう、パスと原因を付けて返す。
fn read_cached_report(
    path: &std::path::Path,
    cli: &Cli,
    excluded: &[model::Provider],
) -> Result<report::CliReport> {
    let data = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read usage cache {}", path.display()))?;
    let mut report: report::CliReport = serde_json::from_str(&data)
        .with_context(|| format!("failed to parse usage cache {}", path.display()))?;
    filter_cached_report(&mut report, cli, excluded);
    Ok(report)
}

/// TUI を開いたまま `--input` を読み直す。失敗は 1 行の見出しに出て右端で切れるので、原因を
/// パスより先に置く。
fn reread_cached_report(
    path: &std::path::Path,
    cli: &Cli,
    excluded: &[model::Provider],
) -> Result<report::CliReport> {
    read_cached_report(path, cli, excluded)
        .map_err(|error| anyhow::anyhow!("{}: {}", error.root_cause(), path.display()))
}

/// cached `--json` file から statusline を描画する。
fn render_cached_statusline(
    path: &std::path::Path,
    cli: &Cli,
    cfg: &config::Config,
    excluded: &[model::Provider],
    active: Option<&render::ActiveTarget>,
) -> Result<()> {
    let report = read_cached_report(path, cli, excluded)?;
    render::statusline(&report, active, cli.sort_key(), &statusline_opts(cli, cfg))?;
    Ok(())
}

/// `--tui` の画面を、CLI と設定で決まる並び順・色・ディスク欄で開く。
async fn run_tui(
    cli: &Cli,
    cfg: &config::Config,
    diagnostics: diagnostics::Diagnostics,
    initial: Option<report::CliReport>,
    refresh: Option<render::TuiFetch<'_>>,
) -> Result<()> {
    render::tui(
        initial,
        refresh,
        cli.sort_key(),
        color_enabled(cli.no_color),
        diagnostics,
        disk_targets(cli, cfg),
    )
    .await
}

/// fresh に fetch した report を CLI flag に応じた format で描画する。
fn render_reports(
    cli: &Cli,
    cfg: &config::Config,
    reports: &[AccountReport],
    active: Option<&render::ActiveTarget>,
) -> std::io::Result<()> {
    if cli.statusline {
        render::statusline(
            &report::CliReport::from_reports(reports),
            active,
            cli.sort_key(),
            &statusline_opts(cli, cfg),
        )
    } else if cli.json {
        render::json(&report::CliReport::from_reports(reports), cli.sort_key())
    } else {
        render::table(reports, cli.sort_key(), color_enabled(cli.no_color))
    }
}

/// Chrome や network に触れず、入力済み cache だけを描画するモードか判定する。
fn uses_cached_statusline(cli: &Cli) -> bool {
    cli.statusline && cli.input.is_some() && !cli.list_profiles && !cli.init_config
}

fn uses_cached_tui(cli: &Cli) -> bool {
    cli.tui && cli.input.is_some() && !cli.list_profiles && !cli.init_config
}

/// Chrome の Local State から profile を検出する必要があるか判定する。
fn needs_profile_discovery(cli: &Cli, excluded: &[model::Provider]) -> bool {
    // 一覧と設定生成は provider filter にかかわらず Chrome profile が必要。
    // OAuth provider 単独取得とキャッシュ描画では Local State を読まない。
    cli.list_profiles
        || cli.init_config
        || !(uses_cached_statusline(cli) || uses_cached_tui(cli))
            && cli
                .only
                .map_or(BrowserWants::all(), only_wants)
                .without(excluded_browser_wants(excluded))
                .any()
}

/// profile を検出し、info-only flag を処理してから usage を fetch/render する。
async fn run(cli: Cli) -> Result<()> {
    // ディスク容量は利用枠と独立したモード。設定より前に分岐し、`--mount` があれば設定も
    // 読まない。Chrome・Keychain・ネットワーク・共有キャッシュにも触れない。
    if cli.disk {
        return print_disk(&cli);
    }
    if cli.tui
        && !cli.list_profiles
        && !cli.init_config
        && (!std::io::stdin().is_terminal() || !std::io::stdout().is_terminal())
    {
        bail!("--tui requires an interactive terminal (use --json for redirected output)");
    }
    let cfg = if cli.list_profiles || cli.init_config {
        config::Config::default()
    } else {
        config::load(cli.config.as_deref())
    };
    let excluded = excluded_providers(&cli, &cfg);
    let diagnostics = diagnostics::Diagnostics::new(cli.tui);

    // キャッシュ描画は Chrome の Local State、network、Keychain のいずれにも依存させない。
    if uses_cached_statusline(&cli) {
        let path = cli
            .input
            .as_deref()
            .expect("キャッシュ描画モードでは入力パスが存在する");
        let active = active_target(&cli, &cfg);
        render_cached_statusline(path, &cli, &cfg, &excluded, active.as_ref())?;
        return Ok(());
    }

    if uses_cached_tui(&cli) {
        let path = cli
            .input
            .as_deref()
            .expect("キャッシュ描画モードでは入力パスが存在する");
        let initial = read_cached_report(path, &cli, &excluded)?;
        let refresh: render::TuiFetch<'_> =
            Box::new(|| Box::pin(async { reread_cached_report(path, &cli, &excluded) }));
        return run_tui(&cli, &cfg, diagnostics, Some(initial), Some(refresh)).await;
    }

    if excludes_every_provider(&excluded) {
        if cli.tui {
            let empty = report::CliReport::from_reports(&[]);
            return run_tui(&cli, &cfg, diagnostics, Some(empty), None).await;
        }
        render_reports(&cli, &cfg, &[], None)?;
        return Ok(());
    }

    let root = profiles::chrome_root()?;
    let all = if needs_profile_discovery(&cli, &excluded) {
        match profiles::discover(&root) {
            Ok(all) => all,
            // profile 一覧と設定生成は Chrome そのものが目的なので、従来どおり失敗させる。
            Err(error) if cli.list_profiles || cli.init_config => return Err(error),
            // それ以外は Chrome を「provider 0 件」に縮退させる。Antigravity / Grok は
            // Chrome ではなく OAuth token を見るため、Chrome 未導入や Local State 破損で
            // これらまで道連れにすると、`--only` を付けたときだけ結果が出るという
            // 説明のつかない非対称が残る。個々の profile 読み取り失敗を握りつぶして
            // 続行する既存方針(fetch_reports)とも揃う。
            Err(error) => {
                diagnostics.warn(format!("ai-usage: skipping Chrome profiles: {error:#}"));
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };

    if cli.list_profiles {
        list_profiles(&root, &all)?;
        return Ok(());
    }
    if cli.init_config {
        return write_init_config(&root, &all, cli.config.as_deref());
    }

    let targets = filter_targets(build_targets(all, &cli, &cfg), &excluded);
    let want_antigravity = !excluded.contains(&Provider::Antigravity)
        && match cli.only {
            Some(ProviderArg::Antigravity) => true,
            Some(_) => false,
            None => antigravity::available(cfg.antigravity.as_ref()).await,
        };
    let want_grok = !excluded.contains(&Provider::Grok)
        && match cli.only {
            Some(ProviderArg::Grok) => true,
            Some(_) => false,
            None => grok::available(cfg.grok.as_ref()),
        };
    let cache = cache::Cache::new(
        Duration::from_secs(cli.cache_ttl),
        cli.refresh,
        diagnostics.clone(),
    )?;
    let fetch = || {
        fetch_reports(
            &root,
            &targets,
            want_antigravity,
            cfg.antigravity.as_ref(),
            want_grok,
            cfg.grok.as_ref(),
            &cache,
        )
    };
    if cli.tui {
        let refresh: render::TuiFetch<'_> =
            Box::new(|| Box::pin(async { Ok(report::CliReport::from_reports(&fetch().await?)) }));
        return run_tui(&cli, &cfg, diagnostics, None, Some(refresh)).await;
    }
    let reports = fetch().await?;

    let active = cli.statusline.then(|| active_target(&cli, &cfg)).flatten();
    render_reports(&cli, &cfg, &reports, active.as_ref())?;
    Ok(())
}

/// stdout の読み手が先に pipe を閉じたことによる書き込み失敗かどうか。
fn is_broken_pipe(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::BrokenPipe)
    })
}

#[tokio::main]
pub async fn run_cli() -> Result<()> {
    match run(Cli::parse()).await {
        // `ai-usage --json | head` のように読み手が出力を最後まで読まないのは異常ではないため、
        // 残りの出力を捨てて正常終了する。
        Err(error) if is_broken_pipe(&error) => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_credential_failures_keep_the_uncached_error_marker() {
        for key in [Err("keychain denied".to_string()), Ok([0_u8; 16])] {
            let credentials = ChromeCredentials {
                db: PathBuf::from("/dev/null/Cookies"),
                key: Arc::new(OnceLock::from(key)),
                ..ChromeCredentials::default()
            };
            let error = credentials.load().err().unwrap();
            assert!(error.is::<cache::CredentialError>(), "{error:#}");
        }
    }

    #[tokio::test]
    async fn chrome_cache_hits_keep_current_labels_without_loading_credentials() {
        let dir = std::env::temp_dir().join(format!(
            "ai-usage-lazy-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let source = dir.join("Cookies");
        let target = Target {
            profile: profile("Default", "Work"),
            label: Some("current label".to_string()),
            wants: BrowserWants::all(),
        };
        let credentials = Arc::new(ChromeCredentials {
            db: source.clone(),
            ..ChromeCredentials::default()
        });
        let job = Job::chrome(
            &target,
            FetchSpec::Claude(Arc::clone(&credentials)),
            &source,
            "auth".to_string(),
        );
        let cache = cache::Cache::at(dir.join("cache"), Duration::from_secs(120), false);
        cache
            .fetch(&job.cache_key, "auth", async {
                Ok(UsageRow::single(model::Usage {
                    email: Some("you@example.com".to_string()),
                    ..model::Usage::default()
                }))
            })
            .await
            .unwrap();
        let reports = run_jobs(http::clients().unwrap(), vec![job], cache.request()).await;
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].label.as_deref(), Some("current label"));
        assert_eq!(
            reports[0].usage.as_ref().unwrap().email.as_deref(),
            Some("you@example.com")
        );
        assert!(credentials.key.get().is_none());
        assert!(credentials.cookies.get().is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn configured_token_path_does_not_share_results_with_the_agy_command() {
        // 指定が無いときに見つかるファイルを `token_path` で指すと、キーは同じになる。`agy` が返した
        // 別のアカウントの枠を使わないよう、fingerprint で区別する。
        let dir = test_support::TempDir::new();
        let path = dir.write("token.json", "{}");
        let configured = Some(path.display().to_string());
        let antigravity = config::AntigravityCfg {
            token_path: configured.clone(),
            ..Default::default()
        };
        let job = Job::oauth(
            "Antigravity",
            None,
            FetchSpec::Antigravity(Some(antigravity)),
        );
        assert_eq!(job.cache_key, cache::key(Provider::Antigravity, &path));
        assert_ne!(job.fingerprint, cache::file_fingerprint(&path));

        // Grok の取得方法は 1 つなので、ファイルが同じなら結果も同じ。
        let grok = config::GrokCfg {
            auth_path: configured,
            ..Default::default()
        };
        let job = Job::oauth("Grok", None, FetchSpec::Grok(Some(grok)));
        assert_eq!(job.fingerprint, cache::file_fingerprint(&path));
    }

    #[test]
    fn claude_config_path_treats_empty_env_as_unset() {
        let home = PathBuf::from("/home/u");

        // 通常: $CLAUDE_CONFIG_DIR/.claude.json。
        assert_eq!(
            resolve_claude_config_path(Some(OsString::from("/cfg")), Some(home.clone())),
            PathBuf::from("/cfg/.claude.json")
        );
        // 未設定: home 直下。
        assert_eq!(
            resolve_claude_config_path(None, Some(home.clone())),
            PathBuf::from("/home/u/.claude.json")
        );

        // 空文字は未設定と同じ。`export CLAUDE_CONFIG_DIR="$未定義変数"` を書いた shell から
        // 起動しても、相対 path `.claude.json` に落ちて cwd の無関係な file を読まない。
        let from_empty = resolve_claude_config_path(Some(OsString::new()), Some(home));
        assert_eq!(from_empty, PathBuf::from("/home/u/.claude.json"));
        assert!(
            from_empty.is_absolute(),
            "cwd 相対に落ちてはいけない: {}",
            from_empty.display()
        );
    }

    #[test]
    fn color_is_disabled_only_by_flag_non_empty_no_color_or_dumb_term() {
        let xterm = || Some("xterm-256color".to_string());

        // --no-color が最優先。
        assert!(!resolve_color_enabled(true, None, xterm()));
        // NO_COLOR は値の中身を問わず無効化する(仕様どおり "0" でも無効)。
        assert!(!resolve_color_enabled(
            false,
            Some(OsString::from("1")),
            xterm()
        ));
        assert!(!resolve_color_enabled(
            false,
            Some(OsString::from("0")),
            xterm()
        ));
        // 空の NO_COLOR は「未設定」と同じ(no-color.org: "present and not an empty string")。
        assert!(resolve_color_enabled(false, Some(OsString::new()), xterm()));
        // TERM=dumb は色なし、TERM 未設定 / 非 UTF-8 は色あり。
        assert!(!resolve_color_enabled(
            false,
            None,
            Some("dumb".to_string())
        ));
        assert!(resolve_color_enabled(false, None, None));
    }

    #[test]
    fn toml_str_roundtrips_through_toml_parser() {
        // 重要な不変条件は「生成した config.toml が壊れず、元の値へ round-trip する」こと。
        // toml クレートは `"` を含む値を single-quote literal にするなど形式は選ぶため、
        // 出力の見た目ではなく、TOML として parse し直して元の文字列に戻るかを検証する。
        for s in [
            "work",
            "a\"b",
            "a\\b",
            "quote\"and\\slash",
            "日本語プロファイル",
            "",
        ] {
            let line = format!("v = {}", toml_str(s));
            let map: HashMap<String, String> = toml::from_str(&line)
                .unwrap_or_else(|e| panic!("toml_str({s:?}) produced invalid TOML {line:?}: {e}"));
            assert_eq!(
                map.get("v").map(String::as_str),
                Some(s),
                "round-trip mismatch for {s:?} via {line:?}"
            );
        }
        // bare 値ではなく必ずクオートで囲まれる(TOML の key/value を壊さない)。
        assert!(toml_str("work").starts_with(['"', '\'']));
    }

    fn bw(claude: bool, codex: bool, pixellab: bool) -> BrowserWants {
        BrowserWants {
            claude,
            codex,
            pixellab,
        }
    }

    #[test]
    fn resolve_wants_only_flag_takes_precedence() {
        // --only は config より優先され、その provider だけ true になる。
        let cfg = config::ProfileCfg {
            matcher: "Work".to_string(),
            label: None,
            providers: Some(vec![
                "claude".to_string(),
                "codex".to_string(),
                "pixellab".to_string(),
            ]),
        };
        let rows = [(&cfg, 0)];
        // config で 3 種全て true でも、--only codex なら codex だけ。
        assert_eq!(
            config_row_wants(&rows, Some(ProviderArg::Codex)),
            vec![bw(false, true, false)]
        );
        assert_eq!(
            config_row_wants(&rows, Some(ProviderArg::Claude)),
            vec![bw(true, false, false)]
        );
        assert_eq!(
            config_row_wants(&rows, Some(ProviderArg::Pixellab)),
            vec![bw(false, false, true)]
        );

        // --only antigravity / grok は Chrome 系 provider をすべて false にする(別経路で取得)。
        for only in [ProviderArg::Antigravity, ProviderArg::Grok] {
            assert_eq!(
                config_row_wants(&rows, Some(only)),
                vec![bw(false, false, false)]
            );
        }

        // config の providers に無い provider でも、--only で指定すれば表示する。
        let claude_only = config::ProfileCfg {
            providers: Some(vec!["claude".to_string()]),
            ..cfg
        };
        assert_eq!(
            config_row_wants(&[(&claude_only, 0)], Some(ProviderArg::Codex)),
            vec![bw(false, true, false)]
        );
        // config の行が無い profile も同じ。
        let cli = Cli::parse_from(["ai-usage", "--only", "codex"]);
        assert_eq!(resolve_wants(&cli), bw(false, true, false));
    }

    #[test]
    fn resolve_wants_falls_back_to_config_then_all() {
        // --only 無し → config の providers。
        let cfg = config::ProfileCfg {
            matcher: "Work".to_string(),
            label: None,
            providers: Some(vec!["claude".to_string(), "pixellab".to_string()]),
        };
        assert_eq!(
            config_row_wants(&[(&cfg, 0)], None),
            vec![bw(true, false, true)]
        );

        // config も無ければ全 provider true(既定)。
        assert_eq!(
            resolve_wants(&Cli::parse_from(["ai-usage"])),
            BrowserWants::all()
        );
    }

    #[test]
    fn per_provider_rows_keep_their_labels_with_profile_and_only_filters() {
        // 同じディレクトリに provider 別の行を書いた設定は、--profile / --only を付けても
        // 各 provider をその行の label で表示する。
        let cfg = config::Config {
            profiles: vec![
                profile_cfg("Default", Some("claude-label"), Some(&["claude"])),
                profile_cfg("Default", Some("codex-label"), Some(&["codex"])),
            ],
            ..Default::default()
        };
        let rows = |args: &[&str]| {
            let cli = Cli::parse_from(std::iter::once("ai-usage").chain(args.iter().copied()));
            build_targets(
                vec![profile("Default", "Work"), profile("Profile 2", "Home")],
                &cli,
                &cfg,
            )
            .into_iter()
            .map(|target| (target.profile.dir, target.label, target.wants))
            .collect::<Vec<_>>()
        };
        let labeled = |label: &str, wants| ("Default".to_string(), Some(label.to_string()), wants);
        let both = vec![
            labeled("claude-label", bw(true, false, false)),
            labeled("codex-label", bw(false, true, false)),
        ];
        assert_eq!(rows(&[]), both);
        assert_eq!(rows(&["--profile", "Work"]), both);
        let codex = vec![labeled("codex-label", bw(false, true, false))];
        assert_eq!(rows(&["--only", "codex"]), codex);
        assert_eq!(rows(&["--profile", "Default", "--only", "codex"]), codex);
        // どの行も受け持たない provider は、--only の優先により先頭行で表示する。
        assert_eq!(
            rows(&["--only", "pixellab"]),
            vec![labeled("claude-label", bw(false, false, true))]
        );
        // config に無い profile を --profile で選んだときは既定値で表示する。
        assert_eq!(
            rows(&["--profile", "Home"]),
            vec![("Profile 2".to_string(), None, BrowserWants::all())]
        );
    }

    #[test]
    fn fetch_spec_owns_its_provider_identity() {
        assert_eq!(
            FetchSpec::Claude(Arc::default()).provider(),
            Provider::Claude
        );
        assert_eq!(FetchSpec::Codex(Arc::default()).provider(), Provider::Codex);
        assert_eq!(
            FetchSpec::PixelLab(Arc::default()).provider(),
            Provider::PixelLab
        );
        assert_eq!(
            FetchSpec::Antigravity(None).provider(),
            Provider::Antigravity
        );
        assert_eq!(FetchSpec::Grok(None).provider(), Provider::Grok);
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn chrome_discovery_reports_denied_profiles_and_keeps_other_targets() {
        use std::os::unix::fs::PermissionsExt;

        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                for dir in ["Restricted", "Excluded"] {
                    let _ = std::fs::set_permissions(
                        self.0.join(dir).join("Network"),
                        std::fs::Permissions::from_mode(0o700),
                    );
                }
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let fixture = Fixture(std::env::temp_dir().join(format!(
            "ai-usage-discovery-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )));
        for dir in ["Restricted", "Excluded", "Empty", "Healthy"] {
            std::fs::create_dir_all(fixture.0.join(dir).join("Network")).unwrap();
        }
        let db = fixture.0.join("Healthy/Network/Cookies");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE cookies (host_key TEXT, name TEXT, encrypted_value BLOB);
             INSERT INTO cookies VALUES ('.claude.ai', 'sessionKey', X'01');",
        )
        .unwrap();
        drop(conn);
        std::fs::copy(&db, fixture.0.join("Restricted/Cookies")).unwrap();
        for dir in ["Restricted", "Excluded"] {
            std::fs::set_permissions(
                fixture.0.join(dir).join("Network"),
                std::fs::Permissions::from_mode(0o000),
            )
            .unwrap();
        }
        let denied_path = fixture.0.join("Restricted/Network/Cookies");
        let cause = std::fs::metadata(&denied_path).unwrap_err();
        if cause.kind() != std::io::ErrorKind::PermissionDenied {
            eprintln!("skipping permission test: directory permissions are not enforced");
            return;
        }
        assert_eq!(cause.kind(), std::io::ErrorKind::PermissionDenied);

        let targets: Vec<_> = [
            "Restricted",
            "Restricted",
            "Excluded",
            "Empty",
            "Ghost",
            "Healthy",
        ]
        .into_iter()
        .map(|dir| Target {
            profile: profile(dir, dir),
            label: None,
            wants: if dir == "Excluded" {
                BrowserWants::none()
            } else {
                BrowserWants::all()
            },
        })
        .collect();
        let diagnostics = diagnostics::Diagnostics::new(true);
        let key = ChromeKey::default();
        // Discovery failures must be diagnosed again on the next collection, not cached.
        for _ in 0..2 {
            let jobs = chrome_jobs(&fixture.0, &targets, &key, &diagnostics).unwrap();
            assert_eq!(jobs.len(), 1);
            assert_eq!(jobs[0].meta.profile_name, "Healthy");
            let warnings = diagnostics.take();
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(warnings[0].contains("Restricted"), "{warnings:?}");
            assert!(warnings[0].contains(&denied_path.display().to_string()));
            assert!(warnings[0].contains(&cause.to_string()));
            assert!(key.get().is_none());
        }

        // An OAuth cache hit must still reach the caller with the captured warning.
        let grok = config::GrokCfg {
            auth_path: Some(fixture.0.join("auth.json").to_string_lossy().into_owned()),
            ..Default::default()
        };
        let job = Job::oauth("Grok", None, FetchSpec::Grok(Some(grok.clone())));
        let mut cache = cache::Cache::at(fixture.0.join("cache"), Duration::from_secs(120), false);
        cache.diagnostics = diagnostics.clone();
        cache
            .fetch(&job.cache_key, &job.fingerprint, async {
                Ok(UsageRow::single(model::Usage::default()))
            })
            .await
            .unwrap();
        let reports = fetch_reports(
            &fixture.0,
            &targets[..5],
            false,
            None,
            true,
            Some(&grok),
            &cache,
        )
        .await
        .unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].provider, Provider::Grok);
        assert!(reports[0].usage.is_ok());
        assert_eq!(diagnostics.take().len(), 1);
    }

    #[test]
    fn a_broken_cookie_store_is_skipped_and_the_rest_follow_the_wanted_providers() {
        let root = test_support::TempDir::new();
        let sessions = [
            ("claude", ".claude.ai", "sessionKey"),
            (
                "codex",
                ".chatgpt.com",
                "__Secure-next-auth.session-token.0",
            ),
            ("pixellab", "www.pixellab.ai", "supabase-auth-token"),
        ];
        // SQLite ではないファイル。Chrome の更新や書き込みの途中でも読めないことがある。
        root.write("Broken/Cookies", "not a database");
        for (dir, value) in [("All", "X'01'"), ("SignedOut", "X''")] {
            let db = root.write(&format!("{dir}/Cookies"), "");
            let conn = rusqlite::Connection::open(db).unwrap();
            conn.execute_batch(
                "CREATE TABLE cookies (host_key TEXT, name TEXT, encrypted_value BLOB);",
            )
            .unwrap();
            for (_, host, name) in sessions {
                conn.execute_batch(&format!(
                    "INSERT INTO cookies VALUES ('{host}', '{name}', {value});"
                ))
                .unwrap();
            }
        }
        let wants = |claude, codex, pixellab| BrowserWants {
            claude,
            codex,
            pixellab,
        };
        let target = |dir: &str, wants| Target {
            profile: profile(dir, dir),
            label: None,
            wants,
        };
        let targets = [
            target("Broken", BrowserWants::all()),
            // 値の空いた Cookie は、サインアウト済みとして数えない。
            target("SignedOut", BrowserWants::all()),
            target("All", BrowserWants::all()),
            target("All", wants(false, true, false)),
            target("All", wants(true, false, true)),
        ];
        let diagnostics = diagnostics::Diagnostics::new(true);
        let key = ChromeKey::default();
        let jobs = chrome_jobs(root.path(), &targets, &key, &diagnostics).unwrap();

        let providers: Vec<_> = jobs.iter().map(|job| job.fetch.provider()).collect();
        assert_eq!(
            providers,
            [
                Provider::Claude,
                Provider::Codex,
                Provider::PixelLab,
                Provider::Codex,
                Provider::Claude,
                Provider::PixelLab,
            ]
        );
        let warnings = diagnostics.take();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let path = root.path().join("Broken/Cookies");
        assert!(warnings[0].contains("skipping Chrome profile Broken"));
        assert!(warnings[0].contains(&path.display().to_string()));
        assert!(warnings[0].contains("not a database"), "{warnings:?}");
        // サインインの有無を調べる段階では、Keychain に触れない。
        assert!(key.get().is_none());
    }

    #[test]
    fn chrome_failure_degrades_only_when_oauth_targets_remain() {
        let diagnostics = diagnostics::Diagnostics::new(true);
        // Keychain 拒否などで Chrome 系 job が取れなくても、Antigravity / Grok が対象に
        // 残っているなら Chrome 行だけを諦めて続行する(OAuth provider を巻き添えにしない)。
        let degraded =
            chrome_jobs_or_degrade(Err(anyhow::anyhow!("keychain denied")), true, &diagnostics)
                .unwrap();
        assert!(degraded.is_empty());

        // Chrome だけが対象なら、原因の分かる元のエラーをそのまま返す。
        let fatal =
            chrome_jobs_or_degrade(Err(anyhow::anyhow!("keychain denied")), false, &diagnostics)
                .err()
                .expect("Chrome だけが対象なら失敗を握り潰さない");
        assert_eq!(fatal.to_string(), "keychain denied");

        // 成功時は job をそのまま通す(OAuth 対象の有無で中身を変えない)。
        for has_oauth in [true, false] {
            let jobs = chrome_jobs_or_degrade(
                Ok(vec![Job::oauth("Grok", None, FetchSpec::Grok(None))]),
                has_oauth,
                &diagnostics,
            )
            .unwrap();
            assert_eq!(jobs.len(), 1);
            assert_eq!(jobs[0].fetch.provider(), Provider::Grok);
        }
    }

    fn profile(dir: &str, name: &str) -> Profile {
        Profile {
            dir: dir.to_string(),
            name: name.to_string(),
            email: None,
        }
    }

    fn profile_cfg(
        matcher: &str,
        label: Option<&str>,
        providers: Option<&[&str]>,
    ) -> config::ProfileCfg {
        config::ProfileCfg {
            matcher: matcher.to_string(),
            label: label.map(str::to_string),
            providers: providers.map(|list| list.iter().map(|s| s.to_string()).collect()),
        }
    }

    fn target_names(targets: &[Target]) -> Vec<&str> {
        targets.iter().map(|t| t.profile.name.as_str()).collect()
    }

    #[test]
    fn build_targets_filters_by_cli_profile_using_name_or_dir() {
        // --profile は表示名と on-disk dir のどちらでも照合し、discovery 順を保つ。
        let all = || vec![profile("Default", "home"), profile("Profile 2", "Work")];
        let cfg = config::Config::default();

        let by_name = Cli::parse_from(["ai-usage", "--profile", "work"]);
        assert_eq!(
            target_names(&build_targets(all(), &by_name, &cfg)),
            vec!["Work"]
        );

        let by_dir = Cli::parse_from(["ai-usage", "--profile", "default"]);
        assert_eq!(
            target_names(&build_targets(all(), &by_dir, &cfg)),
            vec!["home"]
        );

        // 複数指定は discovery 順(config 順ではない)で返る。
        let both = Cli::parse_from(["ai-usage", "--profile", "Work,home"]);
        assert_eq!(
            target_names(&build_targets(all(), &both, &cfg)),
            vec!["home", "Work"]
        );

        // 一致しない指定は空になる(存在しない profile を勝手に補完しない)。
        let missing = Cli::parse_from(["ai-usage", "--profile", "nope"]);
        assert!(build_targets(all(), &missing, &cfg).is_empty());
    }

    #[test]
    fn build_targets_does_not_fetch_a_profile_twice() {
        let all = vec![profile("Default", "Work"), profile("Profile 2", "work")];
        let cfg = config::Config {
            profiles: vec![
                profile_cfg("Work", None, None),
                profile_cfg("Work", None, None),
                profile_cfg("Default", None, None),
            ],
            ..Default::default()
        };
        let targets = build_targets(all, &Cli::parse_from(["ai-usage"]), &cfg);
        let dirs: Vec<_> = targets.iter().map(|t| t.profile.dir.as_str()).collect();
        assert_eq!(dirs, ["Default", "Profile 2"]);
    }

    #[test]
    fn build_targets_preserves_disjoint_provider_settings_for_one_directory() {
        let cfg = config::Config {
            profiles: vec![
                profile_cfg("Default", Some("claude-label"), Some(&["claude"])),
                profile_cfg("Default", Some("codex-label"), Some(&["codex"])),
                profile_cfg("Default", Some("duplicate"), Some(&["claude", "pixellab"])),
            ],
            ..Default::default()
        };
        let targets = build_targets(
            vec![profile("Default", "Work")],
            &Cli::parse_from(["ai-usage"]),
            &cfg,
        );
        assert_eq!(targets.len(), 3);
        assert_eq!(targets[0].label.as_deref(), Some("claude-label"));
        assert_eq!(targets[1].label.as_deref(), Some("codex-label"));
        assert!(targets[0].wants.claude);
        assert!(targets[1].wants.codex);
        assert!(!targets[2].wants.claude);
        assert!(targets[2].wants.pixellab);
    }

    #[test]
    fn profile_matcher_uses_unique_directories_for_ambiguous_names() {
        let all = vec![
            profile("Default", "Work"),
            profile("Profile 2", "work"),
            profile("Profile 3", "Home"),
        ];
        assert_eq!(profile_matcher(&all[0], &all), "Default");
        assert_eq!(profile_matcher(&all[1], &all), "Profile 2");
        assert_eq!(profile_matcher(&all[2], &all), "Home");
        let collision = vec![profile("Default", "Home"), profile("Profile 2", "Default")];
        assert_eq!(profile_matcher(&collision[1], &collision), "Profile 2");
        let cfg = config::Config {
            profiles: vec![profile_cfg("Default", None, None)],
            ..Default::default()
        };
        assert_eq!(
            build_targets(collision, &Cli::parse_from(["ai-usage"]), &cfg)[0]
                .profile
                .dir,
            "Default"
        );
    }

    #[test]
    fn build_targets_uses_config_order_then_falls_back_to_auto_discovery() {
        let all = || vec![profile("Default", "home"), profile("Profile 2", "Work")];
        let cli = Cli::parse_from(["ai-usage"]);

        // config [[profiles]] があれば、その記述順で並べ label / providers も反映する。
        let cfg = config::Config {
            profiles: vec![
                profile_cfg("Work", Some("work"), None),
                profile_cfg("home", None, Some(&["claude"])),
                // 検出されなかった profile 行は黙って落とす。
                profile_cfg("Missing", None, None),
            ],
            ..Default::default()
        };
        let targets = build_targets(all(), &cli, &cfg);
        assert_eq!(target_names(&targets), vec!["Work", "home"]);
        assert_eq!(targets[0].label.as_deref(), Some("work"));
        assert_eq!(targets[0].wants, BrowserWants::all());
        assert!(targets[1].label.is_none());
        assert_eq!(targets[1].wants, bw(true, false, false));

        // config が空なら auto-discover。discovery 順のまま label 無し・全 provider。
        let auto = build_targets(all(), &cli, &config::Config::default());
        assert_eq!(target_names(&auto), vec!["home", "Work"]);
        assert!(auto.iter().all(|t| t.label.is_none()));
        assert!(auto.iter().all(|t| t.wants == BrowserWants::all()));

        // --profile は config 選択より優先される(config 順ではなく discovery 順になる)。
        let pinned = Cli::parse_from(["ai-usage", "--profile", "home"]);
        assert_eq!(
            target_names(&build_targets(all(), &pinned, &cfg)),
            vec!["home"]
        );
    }

    #[test]
    fn statusline_hide_prefers_cli_over_config_and_drops_unknown_names() {
        let cfg = config::Config {
            statusline: Some(config::StatuslineCfg {
                hide: vec![
                    "claude".to_string(),
                    "GROK".to_string(),
                    "unknown".to_string(),
                ],
            }),
            ..Default::default()
        };

        // CLI 指定があれば config を完全に置き換える(部分マージはしない)。
        let cli = Cli::parse_from(["ai-usage", "--statusline-hide", "codex,pixellab"]);
        assert_eq!(
            resolve_statusline_hide(&cli, &cfg),
            vec![Provider::Codex, Provider::PixelLab]
        );

        // CLI 未指定なら config を使う。大文字小文字は無視し、未知の名前は黙って捨てる
        // (新しい provider 名が書かれた config を古い binary が読んでも落とさないため)。
        let cli = Cli::parse_from(["ai-usage"]);
        assert_eq!(
            resolve_statusline_hide(&cli, &cfg),
            vec![Provider::Claude, Provider::Grok]
        );

        // [statusline] が無ければ何も隠さない。
        assert!(resolve_statusline_hide(&cli, &config::Config::default()).is_empty());
    }

    #[test]
    fn disk_targets_follow_the_cli_flag_and_tui_config() {
        let tui = |disk: Option<bool>| config::Config {
            tui: Some(config::TuiCfg {
                disk,
                disk_mounts: vec!["/Volumes/Archive".to_string()],
            }),
            ..Default::default()
        };
        let cli = Cli::parse_from(["ai-usage", "--tui"]);
        // 設定が無くても起動ディスクは表示する。
        assert_eq!(
            disk_targets(&cli, &config::Config::default()),
            [disk::Target::Startup]
        );
        assert_eq!(
            disk_targets(&cli, &tui(None)),
            [
                disk::Target::Startup,
                disk::Target::Mount("/Volumes/Archive".into())
            ]
        );
        assert!(disk_targets(&cli, &tui(Some(false))).is_empty());
        // `--no-disk` は設定で有効にしていても優先する。
        let no_disk = Cli::parse_from(["ai-usage", "--tui", "--no-disk"]);
        assert!(disk_targets(&no_disk, &tui(Some(true))).is_empty());
    }

    #[test]
    fn omitted_sort_is_the_soonest_reset_only_in_the_tui() {
        let parse = |args: &[&str]| {
            Cli::try_parse_from(std::iter::once("ai-usage").chain(args.iter().copied())).unwrap()
        };
        // 省略は None のまま持つ。clap の固定の既定値を戻すと、TUI の既定が効かなくなる。
        assert!(parse(&["--tui"]).sort.is_none());
        for (args, expected) in [
            (&[][..], SortKey::Provider),
            (&["--json"], SortKey::Provider),
            (&["--statusline"], SortKey::Provider),
            (
                &["--statusline", "--input", "usage.json"],
                SortKey::Provider,
            ),
            (&["--tui"], SortKey::WeeklyReset),
            (&["--tui", "--input", "usage.json"], SortKey::WeeklyReset),
            // 明示した値はどのモードでも優先する。
            (&["--tui", "--sort", "provider"], SortKey::Provider),
            (&["--tui", "--sort", "weekly-usage"], SortKey::WeeklyUsage),
            (&["--tui", "--sort", "weekly-reset"], SortKey::WeeklyReset),
            (&["--sort", "weekly-reset"], SortKey::WeeklyReset),
            (&["--json", "--sort", "weekly-usage"], SortKey::WeeklyUsage),
            (
                &["--statusline", "--sort", "weekly-reset"],
                SortKey::WeeklyReset,
            ),
        ] {
            assert_eq!(parse(args).sort_key(), expected, "{args:?}");
        }
    }

    #[test]
    fn disk_mode_rejects_other_modes_and_requires_disk_for_mount() {
        use clap::error::ErrorKind;

        let parse = |args: &[&str]| {
            Cli::try_parse_from(std::iter::once("ai-usage").chain(args.iter().copied()))
        };
        for other in [
            &["--tui"][..],
            &["--statusline"],
            &["--input", "/tmp/ai-usage-cache.json"],
            &["--list-profiles"],
            &["--init-config"],
        ] {
            let args: Vec<&str> = std::iter::once("--disk")
                .chain(other.iter().copied())
                .collect();
            let error = parse(&args).err().expect("併用できないモード");
            assert_eq!(error.kind(), ErrorKind::ArgumentConflict, "{other:?}");
        }
        let error = parse(&["--mount", "/"])
            .err()
            .expect("--mount は --disk 専用");
        assert_eq!(error.kind(), ErrorKind::MissingRequiredArgument);
        // 空のマウントポイントを黙って捨てて既定の対象に戻すと、指定した一覧だけを読むという
        // 意味が崩れるため、引数の誤りにする。
        let error = parse(&["--disk", "--mount", ""])
            .err()
            .expect("空のマウントポイント");
        assert_eq!(error.kind(), ErrorKind::InvalidValue);

        // 利用者が設定したコマンド列に --disk を足して呼ばれても動くよう、使用量向けの指定と
        // TUI の表示設定は併用できる (--disk では使わない)。
        let cli = parse(&[
            "--json",
            "--profile",
            "Work",
            "--only",
            "codex",
            "--sort",
            "weekly-usage",
            "--cache-ttl",
            "0",
            "--refresh",
            "--no-disk",
            "--logos",
            "--compact",
            "--reset-at",
            "--statusline-hide",
            "grok",
            "--active-profile",
            "Work",
            "--debug",
            "--disk",
            "--mount",
            "/",
            "--mount",
            "/Volumes/Archive",
        ])
        .unwrap();
        assert!(cli.disk && cli.json);
        assert_eq!(cli.mount, ["/", "/Volumes/Archive"]);
    }

    #[test]
    fn disk_mode_targets_use_mounts_or_tui_config_but_not_display_switches() {
        let cfg = || config::Config {
            tui: Some(config::TuiCfg {
                disk: Some(false),
                disk_mounts: vec!["/Volumes/Archive".to_string()],
            }),
            ..Default::default()
        };
        // --mount があれば config を読まず、指定した順に並べる。
        let cli = Cli::parse_from([
            "ai-usage",
            "--disk",
            "--mount",
            "/Volumes/Photos/",
            "--mount",
            "/",
            "--mount",
            "/Volumes//Photos",
        ]);
        assert_eq!(
            disk_mode_targets(&cli, || panic!("--mount では config を読まない")),
            [
                disk::Target::Mount("/Volumes/Photos".into()),
                disk::Target::Startup
            ]
        );
        // 無ければ起動ディスクと [tui] disk_mounts。[tui] disk = false と --no-disk は
        // TUI の欄の表示設定なので、--disk には効かない。
        for args in [
            &["ai-usage", "--disk"][..],
            &["ai-usage", "--disk", "--no-disk"],
        ] {
            assert_eq!(
                disk_mode_targets(&Cli::parse_from(args), cfg),
                [
                    disk::Target::Startup,
                    disk::Target::Mount("/Volumes/Archive".into())
                ],
                "{args:?}"
            );
        }
        assert_eq!(
            disk_mode_targets(
                &Cli::parse_from(["ai-usage", "--disk"]),
                config::Config::default
            ),
            [disk::Target::Startup]
        );
    }

    #[test]
    fn global_exclusion_filters_fetch_targets_and_cached_accounts() {
        let cfg = config::Config {
            profiles: vec![
                profile_cfg("Default", Some("claude-label"), Some(&["claude"])),
                profile_cfg("Default", Some("codex-label"), Some(&["codex"])),
                profile_cfg("Default", Some("pixel-label"), Some(&["pixellab"])),
            ],
            providers: Some(config::ProvidersCfg {
                exclude: vec!["CoDeX".into(), "GROK".into(), "unknown".into()],
            }),
            ..Default::default()
        };
        let cli = Cli::parse_from(["ai-usage"]);
        let excluded = excluded_providers(&cli, &cfg);
        assert_eq!(excluded, [Provider::Codex, Provider::Grok]);

        let targets = filter_targets(
            build_targets(vec![profile("Default", "Work")], &cli, &cfg),
            &excluded,
        );
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].label.as_deref(), Some("claude-label"));
        assert_eq!(targets[1].label.as_deref(), Some("pixel-label"));
        assert!(targets[0].wants.claude);
        assert!(targets[1].wants.pixellab);

        let reports =
            [Provider::Claude, Provider::Codex, Provider::Grok].map(|provider| AccountReport {
                profile_name: "Work".into(),
                profile_email: None,
                label: None,
                provider,
                group_label: None,
                usage: Ok(Default::default()),
            });
        let mut cached = report::CliReport::from_reports(&reports);
        filter_cached_report(&mut cached, &cli, &excluded);
        assert_eq!(cached.accounts.len(), 1);
        assert_eq!(cached.accounts[0].provider, Provider::Claude);

        let explicit = Cli::parse_from(["ai-usage", "--only", "grok"]);
        let excluded = excluded_providers(&explicit, &cfg);
        assert_eq!(excluded, [Provider::Codex]);
        let mut cached = report::CliReport::from_reports(&reports);
        filter_cached_report(&mut cached, &explicit, &excluded);
        assert_eq!(cached.accounts.len(), 1);
        assert_eq!(cached.accounts[0].provider, Provider::Grok);
    }

    #[test]
    fn a_run_ends_early_only_when_every_provider_is_excluded() {
        assert!(excludes_every_provider(&Provider::ALL));
        assert!(!excludes_every_provider(&[]));
        // 1 つでも残っていれば取得する。
        for kept in Provider::ALL {
            let excluded: Vec<_> = Provider::ALL.into_iter().filter(|p| *p != kept).collect();
            assert!(!excludes_every_provider(&excluded), "{kept:?}");
        }
    }

    #[test]
    fn cached_reports_name_the_file_on_failure_and_apply_the_filters() {
        // statusline と TUI の `--input` が共有する読み込み。
        let dir = test_support::TempDir::new();
        let path = dir.path().join("usage.json");
        let cli = Cli::parse_from(["ai-usage", "--tui"]);
        let assert_failure = |cause: &str| {
            let location = path.display().to_string();
            let error = read_cached_report(&path, &cli, &[]).err().unwrap();
            let message = format!("{error:#}");
            assert!(message.contains(&location), "{message}");
            assert!(message.contains(cause), "{message}");
            // 開いたままの TUI では見出しの右端が切れるので、原因から始める。
            let error = reread_cached_report(&path, &cli, &[]).err().unwrap();
            let message = format!("{error:#}");
            assert!(message.starts_with(cause), "{message}");
            assert!(message.contains(&location), "{message}");
        };

        // ファイルが無い。原因だけでは、どのパスを読もうとしたのか分からない。
        assert_failure(&std::fs::read_to_string(&path).unwrap_err().to_string());
        // 書きかけの JSON。
        dir.write(
            "usage.json",
            r#"{"generated_at":"2026-07-01T00:00:00Z","accounts":["#,
        );
        assert_failure("EOF while parsing");

        let reports =
            [Provider::Claude, Provider::Codex, Provider::Grok].map(|provider| AccountReport {
                profile_name: "Work".into(),
                profile_email: None,
                label: None,
                provider,
                group_label: None,
                usage: Ok(Default::default()),
            });
        let text = serde_json::to_string(&report::CliReport::from_reports(&reports)).unwrap();
        dir.write("usage.json", text);
        let providers = |cli: &Cli, excluded: &[Provider]| {
            read_cached_report(&path, cli, excluded)
                .unwrap()
                .accounts
                .iter()
                .map(|account| account.provider)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            providers(&cli, &[Provider::Codex]),
            [Provider::Claude, Provider::Grok]
        );
        let only = Cli::parse_from(["ai-usage", "--tui", "--only", "codex"]);
        assert_eq!(providers(&only, &[]), [Provider::Codex]);
    }

    #[tokio::test]
    async fn only_transient_failures_are_retried_up_to_the_backoff_length() {
        // `failures` 回失敗してから成功する取得を、待ち時間 0 の 3 回までのやり直しで試す。
        async fn attempt(failures: usize, transient: bool) -> (Result<usize>, usize) {
            let calls = std::cell::Cell::new(0);
            let result = fetch_with_retry(&[Duration::ZERO; 3], || {
                let call = calls.get() + 1;
                calls.set(call);
                async move {
                    if call > failures {
                        Ok(call)
                    } else if transient {
                        // provider が付ける文脈で包まれていても、marker は chain から見つける。
                        Err(http::retryable_error(format!("HTTP 503 #{call}")).context("usage"))
                    } else {
                        Err(anyhow::anyhow!("HTTP 401 #{call}"))
                    }
                }
            })
            .await;
            (result, calls.get())
        }

        // 成功したら、やり直さない。
        assert!(matches!(attempt(0, true).await, (Ok(1), 1)));
        // 一時的な失敗は、3 回目のやり直しまでに回復すれば成功として返す。
        assert!(matches!(attempt(1, true).await, (Ok(2), 2)));
        assert!(matches!(attempt(3, true).await, (Ok(4), 4)));
        // 回復しなければ、最後の失敗を返して止まる。
        let (result, calls) = attempt(usize::MAX, true).await;
        assert_eq!(calls, 4);
        assert!(format!("{:#}", result.unwrap_err()).contains("HTTP 503 #4"));
        // 認証の失敗は待っても回復しない。同じ認証情報を送り直さず、すぐに返す。
        let (result, calls) = attempt(usize::MAX, false).await;
        assert_eq!(calls, 1);
        assert_eq!(result.unwrap_err().to_string(), "HTTP 401 #1");
        // 待ち時間は、1 job の期限の中に収まる。
        assert!(RETRY_BACKOFF.iter().sum::<Duration>() < JOB_DEADLINE);
    }

    #[test]
    fn only_broken_pipe_write_errors_end_quietly() {
        let broken = || anyhow::Error::from(std::io::Error::from(std::io::ErrorKind::BrokenPipe));
        assert!(is_broken_pipe(&broken()));
        // context で包まれても chain の io::Error から判定する。
        assert!(is_broken_pipe(&broken().context("writing the table")));
        // 他の I/O 失敗や、文面に "Broken pipe" を含むだけのエラーは従来どおり失敗にする。
        assert!(!is_broken_pipe(&anyhow::Error::from(std::io::Error::from(
            std::io::ErrorKind::PermissionDenied
        ))));
        assert!(!is_broken_pipe(&anyhow::anyhow!(
            "GET https://example.test: Broken pipe"
        )));
    }

    #[test]
    fn profile_discovery_respects_info_oauth_and_cache_modes() {
        // OAuth provider 単独取得では Chrome の Local State を読まない。
        let grok = Cli::parse_from(["ai-usage", "--only", "grok"]);
        assert!(!needs_profile_discovery(&grok, &[]));
        let antigravity = Cli::parse_from(["ai-usage", "--only", "antigravity"]);
        assert!(!needs_profile_discovery(&antigravity, &[]));

        // 一覧・設定生成は --only と併用しても Chrome profile を対象にする。
        let list = Cli::parse_from(["ai-usage", "--only", "grok", "--list-profiles"]);
        assert!(needs_profile_discovery(&list, &[]));
        let init = Cli::parse_from(["ai-usage", "--only", "antigravity", "--init-config"]);
        assert!(needs_profile_discovery(&init, &[]));

        // キャッシュ描画は通常モードでも Chrome に依存しない。
        let cached = Cli::parse_from([
            "ai-usage",
            "--statusline",
            "--input",
            "/tmp/ai-usage-cache.json",
        ]);
        assert!(!needs_profile_discovery(&cached, &[]));

        let cached_tui =
            Cli::parse_from(["ai-usage", "--tui", "--input", "/tmp/ai-usage-cache.json"]);
        assert!(uses_cached_tui(&cached_tui));
        assert!(!needs_profile_discovery(&cached_tui, &[]));

        // 情報表示 flag は cache 指定より優先し、従来どおり profile を検出する。
        let cached_list = Cli::parse_from([
            "ai-usage",
            "--statusline",
            "--input",
            "/tmp/ai-usage-cache.json",
            "--list-profiles",
        ]);
        assert!(needs_profile_discovery(&cached_list, &[]));
        assert!(!uses_cached_statusline(&cached_list));

        let cached_init = Cli::parse_from([
            "ai-usage",
            "--statusline",
            "--input",
            "/tmp/ai-usage-cache.json",
            "--init-config",
        ]);
        assert!(needs_profile_discovery(&cached_init, &[]));
        assert!(!uses_cached_statusline(&cached_init));
        assert!(needs_profile_discovery(&Cli::parse_from(["ai-usage"]), &[]));

        let all_browser_hidden = [Provider::Claude, Provider::Codex, Provider::PixelLab];
        assert!(!needs_profile_discovery(
            &Cli::parse_from(["ai-usage"]),
            &all_browser_hidden,
        ));
        assert!(needs_profile_discovery(&list, &all_browser_hidden));
        assert!(needs_profile_discovery(
            &Cli::parse_from(["ai-usage", "--only", "claude"]),
            &[],
        ));
    }
}
