//! Antigravity(Google の agentic IDE + `agy` CLI)の使用量取得。
//!
//! 以下の 3 経路を順に試す:
//!   1. **Local language_server** — アプリ / IDE と、1.5.31 までの `agy` が、実行中に
//!      localhost HTTPS の Connect-RPC endpoint を提供する。`RetrieveUserQuotaSummary` は
//!      `agy /usage` に表示される "Gemini Models" / "Claude and GPT models" の週次グループを
//!      返し、`GetUserStatus` はアカウント email と plan を補う。
//!   2. **`agy usage --json`** — `agy` の公式コマンド。1.5.32 以降の `agy` は HTTPS の待受を
//!      やめ、残る HTTP の待受も CSRF token を要求する。認証情報もふだんは Keychain に置き、
//!      ファイルには書かないので、1 と 3 では読めない。`agy` が起動していなくても、1 と同じ
//!      グループ別の枠を返す。設定で `token_path` を指定しているときは使わない。
//!   3. **OAuth remote** — `~/.gemini` の OAuth token(必要なら自動 refresh)で
//!      `cloudcode-pa.googleapis.com/v1internal:retrieveUserQuota` を呼ぶ。実行中の
//!      プロセスなしで使えるが、Gemini の per-model 日次 quota に限られる。
//!
//! Claude/Codex と違って Chrome Cookie ではない。1 と 3 は CodexBar に合わせている。詳細は
//! AGENTS.md と <https://github.com/steipete/CodexBar/blob/main/docs/antigravity.md>.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail, ensure};
use chrono::{DateTime, TimeZone, Utc};
use serde_json::{Value, json};
use wreq::{Client, StatusCode};

use crate::config::AntigravityCfg;
use crate::http::{no_retry_after_refresh, post_form, post_json};
use crate::model::{Usage, UsageRow, Window, WindowKind};

const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const CODE_ASSIST: &str = "https://cloudcode-pa.googleapis.com/v1internal";

/// localhost language_server 向けの deadline。相手は同一マシン上のプロセスなので、
/// 正常時は数十 ms で返る。`http.rs` の client と違って未設定だと無期限に待つため、
/// TCP は繋がるが応答を返さない瀕死の language_server にぶら下がると
/// `fetch()` が OAuth へ進めないまま外側の deadline で打ち切られる。
const LOCAL_REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
const LOCAL_CONNECT_TIMEOUT: Duration = Duration::from_secs(1);

/// local 経路全体の上限。`local_endpoints()` は「プロセス × 待受ポート」の直積を返すため、
/// endpoint ごとの timeout だけでは最悪ケースが endpoint 数に比例して伸び、
/// OAuth フォールバックに残る時間が無くなる。local を早く諦めた方が、OAuth までを含めた
/// 取得全体は早く終わる。
const LOCAL_FETCH_TIMEOUT: Duration = Duration::from_secs(5);
/// プロセスと待受ポートの探索にも期限を設け、応答しない外部コマンドを終了させる。
const PROBE_TIMEOUT: Duration = Duration::from_secs(1);

/// 対応する版の `agy` があるときの、取得全体の上限。`lib.rs` の JOB_DEADLINE で打ち切られると
/// 「timed out」としか残らないので、その 1 秒前に自分で終え、`agy` が失敗した理由を返す。
const FETCH_TIMEOUT: Duration = crate::JOB_DEADLINE.saturating_sub(Duration::from_secs(1));
/// `agy` の公式コマンドを打ち切って、OAuth の refresh と取得に残す時間。`agy` の 3 つのコマンドは
/// 合わせて 6〜10 秒かかる(実測)ので、local 経路が上限まで待たされても終わる長さにする。
const OAUTH_RESERVE: Duration = Duration::from_secs(4);
/// 公式コマンドで読む `agy` の最低の版。1.5.28 で `login --status` が加わり、`usage --json` は
/// 残量の不明な枠を「残り 0」と報告しなくなった。それより古い版には渡さない。`usage` を
/// 知らない版で会話の依頼と解釈されると、表示するだけのつもりが利用枠を使う。
const CLI_MIN_VERSION: [u64; 3] = [1, 5, 28];

/// グループ別の枠を返す経路を優先し、どれも使えなければ OAuth remote にフォールバックする。
/// 戻り値は model group ごとに 1 行。
pub async fn fetch(api: &Client, cfg: Option<&AntigravityCfg>) -> Result<Vec<UsageRow>> {
    let deadline = Instant::now() + FETCH_TIMEOUT;
    // local 経路は「速いか、すぐ諦めるか」のどちらかであるべき。ここで頭打ちにしないと、
    // 応答を返さない language_server にぶら下がった時間がそのまま OAuth の取り分を食い、
    // 有効な token があるのに fetch 全体が呼び出し側の deadline で失敗する。
    if let Ok(Ok(rows)) = tokio::time::timeout(LOCAL_FETCH_TIMEOUT, local_fetch()).await
        && !rows.is_empty()
    {
        return Ok(rows);
    }
    let path = std::env::var_os("PATH");
    let agy = agy_candidates(cfg, path.as_deref(), dirs::home_dir().as_deref());
    let token = token_path(cfg);
    cli_or_oauth(&agy, deadline, || oauth_fetch(api, token.as_deref())).await
}

/// `agy` のコマンドで読めなければ `oauth` を試し、どちらも失敗したら `agy` の理由を返す。
async fn cli_or_oauth<F>(
    agy: &[PathBuf],
    deadline: Instant,
    mut oauth: impl FnMut() -> F,
) -> Result<Vec<UsageRow>>
where
    F: Future<Output = Result<Vec<UsageRow>>>,
{
    let limit = deadline
        .saturating_duration_since(Instant::now())
        .saturating_sub(OAUTH_RESERVE);
    let reason = match cli_fetch(agy, limit).await {
        Ok(Some(rows)) => return Ok(rows),
        // 一時エラーは、呼び出し側が取得全体をやり直す。
        Ok(None) => return oauth().await,
        Err(reason) => reason,
    };
    // 取得全体をやり直すと `agy` をもう一度待つことになるので、一時エラーはここでやり直す。
    let oauth = crate::fetch_with_retry(&crate::RETRY_BACKOFF, oauth);
    match tokio::time::timeout_at(deadline.into(), oauth).await {
        Ok(Ok(rows)) => Ok(rows),
        // 今の `agy` はふだん token file を更新しない。OAuth の失敗はたいてい残った古い token の話で、
        // 直し方の手がかりにならないので、`agy` の理由を見せる。
        Ok(Err(_)) | Err(_) => Err(reason),
    }
}

/// Antigravity を表示可能かどうか。token ファイルがあるか、`agy` が起動中なら true。
/// `enabled = false` が明示されている場合は常に false。
pub async fn available(cfg: Option<&AntigravityCfg>) -> bool {
    if matches!(cfg, Some(c) if c.enabled == Some(false)) {
        return false;
    }
    if token_path(cfg).is_some_and(|p| p.exists()) {
        return true;
    }
    tokio::time::timeout(LOCAL_FETCH_TIMEOUT, local_endpoints())
        .await
        .is_ok_and(|endpoints| !endpoints.is_empty())
}

// ============================ ローカル language_server ============================

async fn local_fetch() -> Result<Vec<UsageRow>> {
    let endpoints = local_endpoints().await;
    if endpoints.is_empty() {
        bail!("agy/Antigravity not running");
    }
    let local = Client::builder()
        // language_server は自己署名証明書の localhost HTTPS なので、証明書とホスト名の検証を外す。
        .tls_cert_verification(false)
        .tls_verify_hostname(false)
        // 宛先は必ず 127.0.0.1。wreq は既定でシステム / 環境変数のプロキシを自動適用し、
        // loopback を除外しないため、`HTTPS_PROXY` 設定下では localhost 宛てまで
        // プロキシへ送られてしまう。上で証明書検証を外している以上、CSRF token を
        // 第三者へ渡す経路を作らないよう、この client だけプロキシを明示的に無効化する。
        .no_proxy()
        .timeout(LOCAL_REQUEST_TIMEOUT)
        .connect_timeout(LOCAL_CONNECT_TIMEOUT)
        .build()
        .context("building localhost client")?;
    for endpoint in endpoints {
        if let Ok(rows) = local_quota(&local, &endpoint).await
            && !rows.is_empty()
        {
            return Ok(rows);
        }
    }
    bail!("no quota from local agy server")
}

async fn local_quota(local: &Client, endpoint: &LocalEndpoint) -> Result<Vec<UsageRow>> {
    let base = format!(
        "https://127.0.0.1:{}/exa.language_server_pb.LanguageServerService",
        endpoint.port
    );
    let summary = local_post(
        local,
        &format!("{base}/RetrieveUserQuotaSummary"),
        endpoint.csrf_token.as_deref(),
    )
    .await?;
    let (email, plan) = match local_post(
        local,
        &format!("{base}/GetUserStatus"),
        endpoint.csrf_token.as_deref(),
    )
    .await
    {
        Ok(s) => user_identity(&s),
        Err(_) => (None, None),
    };
    parse_summary(&summary, email, plan)
}

async fn local_post(local: &Client, url: &str, csrf_token: Option<&str>) -> Result<Value> {
    let mut request = local
        .post(url)
        .header("Connect-Protocol-Version", "1")
        .header("Content-Type", "application/json")
        .body("{}");
    if let Some(token) = csrf_token {
        request = request.header("X-Codeium-Csrf-Token", token);
    }
    let resp = request
        .send()
        .await
        .with_context(|| format!("POST {url}"))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .with_context(|| format!("reading POST response from {url}"))?;
    if !status.is_success() {
        bail!("POST {url} returned HTTP {}", status.as_u16());
    }
    serde_json::from_str(&text).with_context(|| format!("parsing {url}"))
}

/// `RetrieveUserQuotaSummary` か `agy usage --json` の group を `UsageRow` に変換する。
/// 前者の項目名は camelCase、後者は snake_case で、表示名も `displayName` / `name` と異なる。
fn parse_summary(v: &Value, email: Option<String>, plan: Option<String>) -> Result<Vec<UsageRow>> {
    let groups = v
        .pointer("/response/groups")
        .or_else(|| v.get("groups"))
        .and_then(|g| g.as_array())
        .context("quota summary has no groups")?;
    let mut rows = Vec::new();
    for g in groups {
        let label = g
            .get("displayName")
            .or_else(|| g.get("name"))
            .and_then(|d| d.as_str())
            .map(short_group_label);
        let mut usage = Usage {
            email: email.clone(),
            plan: plan.clone(),
            ..Usage::default()
        };
        for b in g
            .get("buckets")
            .and_then(|b| b.as_array())
            .into_iter()
            .flatten()
        {
            let weekly = is_weekly(b);
            let kind = if weekly {
                WindowKind::Weekly
            } else {
                WindowKind::FiveHour
            };
            let Some(window) = bucket_to_window(b, kind) else {
                continue;
            };
            // 同じ window 種別の bucket が複数返る場合は、最も残量の少ない(used_percent が
            // 高い)= 最も制約の厳しいものを採用する。先勝ち / 後勝ちだと API のレスポンス
            // 順序次第で過小表示が起きる。
            let target = if weekly {
                &mut usage.long
            } else {
                &mut usage.short
            };
            let should_replace = target
                .as_ref()
                .map(|cur| window.used_percent > cur.used_percent)
                .unwrap_or(true);
            if should_replace {
                *target = Some(window);
            }
        }
        // 利用率を解釈できない group を 0% として表示しない。
        if usage.short.is_none() && usage.long.is_none() {
            continue;
        }
        rows.push(UsageRow {
            group_label: label,
            usage,
        });
    }
    if rows.is_empty() {
        bail!("quota summary has no usable groups");
    }
    Ok(rows)
}

fn user_identity(v: &Value) -> (Option<String>, Option<String>) {
    // GetUserStatus は RetrieveUserQuotaSummary と同じ Connect-RPC のため、
    // `response` で包まれた形 ({"response":{"userStatus":{...}}}) と包まない形の
    // 両方があり得る。parse_summary が `/response/groups` を許容するのに揃え、
    // ここでも wrapper 付き → top-level → 全体、の順に userStatus を解決する。
    let us = v
        .pointer("/response/userStatus")
        .or_else(|| v.get("userStatus"))
        .unwrap_or(v);
    let email = us.get("email").and_then(|e| e.as_str()).map(str::to_string);
    let plan = us
        .pointer("/planStatus/planInfo/planName")
        .and_then(|p| p.as_str())
        .map(str::to_string);
    (email, plan)
}

fn is_weekly(b: &Value) -> bool {
    if let Some(w) = b.get("window").and_then(|w| w.as_str()) {
        return w.to_ascii_lowercase().contains("week");
    }
    if let Some(id) = b
        .get("bucketId")
        .or_else(|| b.get("id"))
        .and_then(|i| i.as_str())
    {
        // `window` / `displayName` と同様に小文字へ揃えてから照合する。ここだけ素の
        // まま比べると `"WeeklyQuota"` のような id が週次と判定されず、displayName も
        // 読まずに末尾の時刻 fallback へ落ちる(v1internal は版ごとに表記が動く)。
        let id = id.to_ascii_lowercase();
        if id.contains("week") {
            return true;
        }
        if id.contains("5h") || id.contains("five") || id.contains("hour") {
            return false;
        }
    }
    if let Some(name) = b
        .get("displayName")
        .or_else(|| b.get("name"))
        .and_then(|n| n.as_str())
        && name.to_ascii_lowercase().contains("week")
    {
        return true;
    }
    // 最後は reset までの時間で判定する。8h 超なら週次 window とみなす。
    bucket_reset(b)
        .map(|r| (r - Utc::now()).num_seconds() > 8 * 3600)
        .unwrap_or(true)
}

fn bucket_to_window(b: &Value, kind: WindowKind) -> Option<Window> {
    // language_server は `{remaining:{remainingFraction}}`、OAuth 経路はトップレベルの
    // `remainingFraction` を返すことがあるため両形式を許容する。
    // どちらも欠落している場合は誤った 0% を作らず、その bucket を無効とする。
    let rf = remaining_fraction(b)?;
    let used = ((1.0 - rf) * 100.0).clamp(0.0, 100.0);
    Some(Window {
        kind,
        used_percent: Some(used),
        resets_at: bucket_reset(b),
    })
}

fn remaining_fraction(b: &Value) -> Option<f64> {
    b.pointer("/remaining/remainingFraction")
        .or_else(|| b.get("remainingFraction"))
        .or_else(|| b.get("remaining_fraction"))
        .and_then(Value::as_f64)
}

fn bucket_reset(b: &Value) -> Option<DateTime<Utc>> {
    let reset = b.get("resetTime").or_else(|| b.get("reset_time"))?;
    if let Some(s) = reset.as_str() {
        return DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|d| d.with_timezone(&Utc))
            .or_else(|| s.parse::<i64>().ok().and_then(epoch_seconds));
    }
    reset.as_i64().and_then(epoch_seconds)
}

fn epoch_seconds(seconds: i64) -> Option<DateTime<Utc>> {
    Utc.timestamp_opt(seconds, 0).single()
}

fn short_group_label(display: &str) -> String {
    let d = display.to_ascii_lowercase();
    if d.contains("gemini") {
        "Gemini".to_string()
    } else if d.contains("claude") || d.contains("gpt") {
        "Claude&GPT".to_string()
    } else {
        display
            .trim_end_matches(" Models")
            .trim_end_matches(" models")
            .to_string()
    }
}

// ============================ agy プロセス検出 ============================

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct LocalEndpoint {
    port: u16,
    /// Antigravity.app / IDE は必須。`agy` は HTTPS で待ち受ける 1.5.31 まで不要。
    csrf_token: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LocalProcess {
    pid: u32,
    csrf_token: Option<String>,
}

async fn local_endpoints() -> Vec<LocalEndpoint> {
    let mut endpoints = Vec::new();
    for process in local_processes().await {
        endpoints.extend(
            listen_ports(process.pid)
                .await
                .into_iter()
                .map(|port| LocalEndpoint {
                    port,
                    csrf_token: process.csrf_token.clone(),
                }),
        );
    }
    endpoints.sort_unstable();
    endpoints.dedup();
    endpoints
}

async fn local_processes() -> Vec<LocalProcess> {
    // app/IDE の CSRF token はコマンドライン引数にしかないため `comm` ではなく
    // `command` を読む。token はリクエストヘッダー以外へ出力しない。
    let Some(text) =
        command_stdout("/bin/ps", &["-ax", "-o", "pid=,command="], PROBE_TIMEOUT).await
    else {
        return Vec::new();
    };
    parse_local_processes(&text)
}

/// 同期の `.output()` は async の期限内でも実行スレッドを塞ぐので、非同期に待つ。
/// 期限切れや呼び出し元のキャンセル時は、子プロセスも終了させる。
async fn command_output(program: impl AsRef<OsStr>, args: &[&str]) -> std::io::Result<Output> {
    tokio::process::Command::new(program)
        .args(args)
        // 起動元のディレクトリにある設定やプラグインを、`agy` に読ませない。
        .current_dir("/")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
}

async fn command_stdout(program: &str, args: &[&str], limit: Duration) -> Option<String> {
    let output = tokio::time::timeout(limit, command_output(program, args))
        .await
        .ok()?
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

fn parse_local_processes(text: &str) -> Vec<LocalProcess> {
    let mut processes = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        let Some((pid, command)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        // `.app` 名に空白があっても、最初の flag より前にある実行ファイル末尾を探せば
        // `.../language_server` を復元できる。
        let name = command
            .split_whitespace()
            .take_while(|part| !part.starts_with("--"))
            .filter_map(|part| part.rsplit('/').next())
            .find(|name| {
                *name == "agy"
                    || name.starts_with("language_server")
                    || name.starts_with("language-server")
            });
        let Ok(pid) = pid.trim().parse() else {
            continue;
        };
        if name == Some("agy") {
            processes.push(LocalProcess {
                pid,
                csrf_token: None,
            });
            continue;
        }
        let antigravity_language_server =
            name.is_some_and(|name| {
                name.starts_with("language_server") || name.starts_with("language-server")
            }) && command.to_ascii_lowercase().contains("antigravity");
        if antigravity_language_server {
            // desktop language server は token 無しでは必ず拒否する。tokenless process を
            // endpoint 候補に入れると、有効な別プロセスより先に誤接続するため除外する。
            // Antigravity の marker がない同名プロセスも別製品の可能性があるため採用しない。
            if let Some(token) = process_arg(command, "--csrf_token") {
                processes.push(LocalProcess {
                    pid,
                    csrf_token: Some(token.to_string()),
                });
            }
        }
    }
    processes
}

fn process_arg<'a>(command: &'a str, flag: &str) -> Option<&'a str> {
    let assignment = format!("{flag}=");
    let mut args = command.split_whitespace();
    while let Some(arg) = args.next() {
        if arg == flag {
            return args.next().filter(|value| !value.starts_with("--"));
        }
        if let Some(value) = arg.strip_prefix(&assignment)
            && !value.is_empty()
        {
            return Some(value);
        }
    }
    None
}

async fn listen_ports(pid: u32) -> Vec<u16> {
    let Some(text) = command_stdout(
        "/usr/sbin/lsof",
        &["-nP", "-iTCP", "-sTCP:LISTEN", "-a", "-p", &pid.to_string()],
        PROBE_TIMEOUT,
    )
    .await
    else {
        return Vec::new();
    };
    parse_listen_ports(&text)
}

/// `lsof -nP -iTCP -sTCP:LISTEN` の出力から loopback の待受ポートだけを拾う。
/// language_server は 127.0.0.1 / [::1] にしか bind しないため、外部 interface への
/// 待受(`*:8080` 等)は別プロセスの port とみなして採用しない。
fn parse_listen_ports(text: &str) -> Vec<u16> {
    let mut ports = Vec::new();
    for line in text.lines().skip(1) {
        if !(line.contains("127.0.0.1") || line.contains("[::1]")) {
            continue;
        }
        if let Some(idx) = line.rfind(':') {
            let num: String = line[idx + 1..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            if let Ok(p) = num.parse() {
                ports.push(p);
            }
        }
    }
    ports
}

// ============================ `agy` の公式コマンド ============================

/// 対応する版の `agy` のうち、最初の 1 つで読む。1 つも無ければ `None`。`limit` は、候補を
/// 探すところから読み終えるまでの上限。
async fn cli_fetch(candidates: &[PathBuf], limit: Duration) -> Result<Option<Vec<UsageRow>>> {
    let fetch = async {
        for agy in candidates {
            if supports_usage(agy).await {
                return cli_usage(agy).await.map(Some);
            }
        }
        Ok(None)
    };
    tokio::time::timeout(limit, fetch)
        .await
        .unwrap_or_else(|_| Err(anyhow!("`agy usage` timed out after {}s", limit.as_secs())))
}

/// `PATH`、公式インストーラーの導入先の順に、`agy` という名前のファイルを並べる。statusline の
/// ように短い `PATH` で起動されても見つかるよう、導入先も見る。相対パスの要素は、起動元の
/// ディレクトリに置かれた別の `agy` を実行しないよう飛ばす。
///
/// 設定で `token_path` を指定しているときは、1 つも返さない。`agy` は別のアカウントでサインイン
/// しているかもしれないので、指定された token で取得する。
fn agy_candidates(
    cfg: Option<&AntigravityCfg>,
    path: Option<&OsStr>,
    home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut found = Vec::new();
    if cfg.is_some_and(|cfg| cfg.token_path.is_some()) {
        return found;
    }
    let locations = path
        .into_iter()
        .flat_map(std::env::split_paths)
        .chain(home.map(|home| home.join(".local/bin")))
        .filter(|dir| dir.is_absolute());
    for agy in locations.map(|dir| dir.join("agy")) {
        if agy.is_file() && !found.contains(&agy) {
            found.push(agy);
        }
    }
    found
}

/// 公式コマンドで読める版かどうか。実行できないものと、版を読み取れないものは使わない。
/// Antigravity の IDE も `agy` という名前の起動コマンドを `PATH` に加えることがあり、`usage` を
/// 渡すとファイル名と解釈されかねない。
async fn supports_usage(agy: &Path) -> bool {
    command_output(agy, &["--version"])
        .await
        .is_ok_and(|output| {
            output.status.success()
                && parse_version(&String::from_utf8_lossy(&output.stdout))
                    .is_some_and(|version| version >= CLI_MIN_VERSION)
        })
}

/// サインインを確かめてから `usage` を呼ぶ。未サインインのまま進めて、使用量の表示で
/// サインインの手続きを始めさせないため。
async fn cli_usage(agy: &Path) -> Result<Vec<UsageRow>> {
    let run = async |args: &[&str]| {
        let output = command_output(agy, args)
            .await
            .with_context(|| format!("running {}", agy.display()))?;
        ensure!(
            output.status.success(),
            "`agy {}` failed: {}",
            args.join(" "),
            failure_reason(&output)
        );
        Ok(output.stdout)
    };
    let login = run(&["login", "--status"]).await?;
    // `Signed in as you@example.com (Google OAuth).` の形。文面が変わっても枠は表示する。
    let email = String::from_utf8_lossy(&login)
        .split_whitespace()
        .find(|word| word.contains('@'))
        .map(str::to_string);
    let usage = run(&["usage", "--json"]).await?;
    let usage: Value = serde_json::from_slice(&usage).context("parsing `agy usage` output")?;
    let data = usage
        .pointer("/command/data")
        .context("`agy usage` returned no quota data")?;
    parse_summary(data, email, None)
}

/// 失敗した `agy` が標準エラーに書いた理由。`Error: ` の行があれば、前後の警告や使い方は除く。
/// 何も書かずに終わったときは終了状態を返す。
fn failure_reason(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let reason = stderr
        .lines()
        .find_map(|line| line.strip_prefix("Error: "))
        .unwrap_or(stderr.trim());
    if reason.is_empty() {
        return output.status.to_string();
    }
    reason.chars().take(160).collect()
}

/// `agy --version` の `1.6.4` を比較できる形にする。`1.7.0-beta` の接尾辞は見ない。版に続けて
/// commit と CPU の種類を別の行に出すのは VS Code 系の起動コマンドなので、`None` にする。
fn parse_version(text: &str) -> Option<[u64; 3]> {
    let text = text.trim();
    if text.contains('\n') {
        return None;
    }
    let mut parts = text.split(['.', '-', '+']).map(str::parse);
    Some([
        parts.next()?.ok()?,
        parts.next()?.ok()?,
        parts.next()?.ok()?,
    ])
}

// ============================ リモート OAuth ============================

async fn oauth_fetch(api: &Client, token: Option<&Path>) -> Result<Vec<UsageRow>> {
    let path = token.context("no ~/.gemini Antigravity token found")?;
    let mut tok = load_token(path)
        .with_context(|| format!("reading Antigravity token {}", path.display()))?;

    // 1 回の fetch で refresh は 1 度だけ(pixellab.rs / grok.rs と同じ制約)。refresh 済みの
    // 経路で出た一時エラーに retryable marker を残すと、`lib.rs` の `fetch_with_retry` が
    // `fetch` ごとやり直し、ディスク上の(更新していない)token を読み直して同じ refresh を
    // 撃ち直す。expiry 起点で最大 4 回、401 が絡めば 1 回の呼び出しで 2 回撃つため合計 8 回に
    // なり、再試行のたびに local_fetch の 5 秒も積み上がって JOB_DEADLINE を食い潰す。
    let mut refreshed = false;
    if tok.expires_in() < 300 {
        tok = refresh(api, &tok)
            .await
            .map_err(no_retry_after_refresh)
            .context("refreshing Antigravity OAuth token")?;
        refreshed = true;
    }

    let url = format!("{CODE_ASSIST}:retrieveUserQuota");
    let (mut status, mut body) = match post_json(api, &url, &tok.access, &json!({})).await {
        Ok(r) => r,
        Err(e) if refreshed => return Err(no_retry_after_refresh(e)),
        Err(e) => return Err(e),
    };
    // refresh 直後の 401 は revoke 等であり、もう一度 refresh しても回復しない。
    if status == StatusCode::UNAUTHORIZED && !refreshed {
        tok = refresh(api, &tok)
            .await
            .map_err(no_retry_after_refresh)
            .context("refreshing after 401")?;
        let r = post_json(api, &url, &tok.access, &json!({}))
            .await
            .map_err(no_retry_after_refresh)?;
        status = r.0;
        body = r.1;
    }
    if status == StatusCode::FORBIDDEN {
        bail!("OAuth token lacks quota permission — open `agy` for full data");
    }
    if !status.is_success() {
        bail!("retrieveUserQuota HTTP {}", status.as_u16());
    }
    parse_buckets(&body)
}

/// `retrieveUserQuota` の bucket(Gemini per-model 日次)を代表 1 行に畳み込む。
fn parse_buckets(v: &Value) -> Result<Vec<UsageRow>> {
    let buckets = v
        .get("buckets")
        .and_then(|b| b.as_array())
        .context("retrieveUserQuota has no buckets")?;
    // 代表値は最も制約の厳しい(remainingFraction が最小の)bucket。
    let mut worst: Option<&Value> = None;
    let mut worst_rf = 2.0_f64;
    for b in buckets {
        let Some(rf) = remaining_fraction(b) else {
            continue;
        };
        if rf <= worst_rf {
            worst_rf = rf;
            worst = Some(b);
        }
    }
    let b = worst.context("retrieveUserQuota returned no usable buckets")?;
    // REQUESTS bucket は 1 日以内に reset されるため短期 window として出す。
    let usage = Usage {
        short: Some(
            bucket_to_window(b, WindowKind::Daily)
                .context("representative quota bucket has no remainingFraction")?,
        ),
        ..Usage::default()
    };
    Ok(vec![UsageRow {
        group_label: Some("Gemini".to_string()),
        usage,
    }])
}

// ============================ トークンと更新処理 ============================

struct Token {
    access: String,
    refresh: String,
    /// Unix 秒。未知の場合は 0。
    expiry: i64,
}

impl Token {
    fn expires_in(&self) -> i64 {
        if self.expiry == 0 {
            return 0;
        }
        self.expiry.saturating_sub(now_secs())
    }
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub(crate) fn token_path(cfg: Option<&AntigravityCfg>) -> Option<PathBuf> {
    if let Some(p) = cfg.and_then(|c| c.token_path.as_ref()) {
        return Some(crate::config::expand_home(p));
    }
    let home = dirs::home_dir()?;
    for rel in [
        ".gemini/antigravity-cli/antigravity-oauth-token",
        ".gemini/oauth_creds.json",
    ] {
        let p = home.join(rel);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

fn load_token(path: &Path) -> Result<Token> {
    let data = std::fs::read_to_string(path)?;
    let v: Value = serde_json::from_str(&data)?;
    // 形は 2 種類: antigravity-cli の {token:{access_token,refresh_token,expiry}} と、
    // oauth_creds.json の flat {access_token,refresh_token,expiry_date}。
    let inner = v.get("token").unwrap_or(&v);
    let access = inner
        .get("access_token")
        .and_then(|a| a.as_str())
        .context("token has no access_token")?
        .to_string();
    let refresh = inner
        .get("refresh_token")
        .and_then(|r| r.as_str())
        .context("token has no refresh_token")?
        .to_string();
    Ok(Token {
        access,
        refresh,
        expiry: parse_expiry(inner),
    })
}

fn parse_expiry(v: &Value) -> i64 {
    // antigravity-cli は ISO-8601 の "expiry"、oauth_creds は epoch-ms の "expiry_date"。
    if let Some(s) = v.get("expiry").and_then(|e| e.as_str())
        && let Ok(d) = DateTime::parse_from_rfc3339(s)
    {
        return d.timestamp();
    }
    if let Some(ms) = v.get("expiry_date").and_then(Value::as_i64) {
        return ms / 1000;
    }
    0
}

async fn refresh(api: &Client, tok: &Token) -> Result<Token> {
    let (id, secret) = oauth_client().context(
        "Antigravity OAuth client unknown — set ANTIGRAVITY_OAUTH_CLIENT_ID/SECRET, or install Antigravity.app",
    )?;
    let form = [
        ("client_id", id.as_str()),
        ("client_secret", secret.as_str()),
        ("refresh_token", tok.refresh.as_str()),
        ("grant_type", "refresh_token"),
    ];
    let (status, body) = post_form(api, TOKEN_URL, &form).await?;
    if !status.is_success() {
        let msg = body
            .get("error_description")
            .or_else(|| body.get("error"))
            .and_then(|e| e.as_str())
            .unwrap_or("unknown");
        bail!("OAuth refresh failed (HTTP {}): {msg}", status.as_u16());
    }
    let access = body
        .get("access_token")
        .and_then(|a| a.as_str())
        .context("refresh response has no access_token")?
        .to_string();
    let expiry = body
        .get("expires_in")
        .and_then(Value::as_i64)
        .map(|s| now_secs().saturating_add(s))
        .unwrap_or(0);
    Ok(Token {
        access,
        refresh: tok.refresh.clone(),
        expiry,
    })
}

/// Antigravity の OAuth client id/secret。env override を優先し、なければ
/// インストール済み `Antigravity.app` から抽出する。リポジトリには埋め込まない。
fn oauth_client() -> Option<(String, String)> {
    if let (Ok(id), Ok(secret)) = (
        std::env::var("ANTIGRAVITY_OAUTH_CLIENT_ID"),
        std::env::var("ANTIGRAVITY_OAUTH_CLIENT_SECRET"),
    ) && !id.is_empty()
        && !secret.is_empty()
    {
        return Some((id, secret));
    }
    discover_from_app()
}

fn discover_from_app() -> Option<(String, String)> {
    let js =
        std::fs::read_to_string("/Applications/Antigravity.app/Contents/Resources/app/out/main.js")
            .ok()?;
    Some((find_client_id(&js)?, find_secret(&js)?))
}

fn find_client_id(s: &str) -> Option<String> {
    const MARKER: &str = ".apps.googleusercontent.com";
    let end = s.find(MARKER)?;
    let bytes = s.as_bytes();
    let mut start = end;
    while start > 0 && {
        let c = bytes[start - 1];
        c.is_ascii_alphanumeric() || c == b'-'
    } {
        start -= 1;
    }
    Some(s[start..end + MARKER.len()].to_string())
}

fn find_secret(s: &str) -> Option<String> {
    let i = s.find("GOCSPX-")?;
    let secret: String = s[i..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(35)
        .collect();
    (secret.len() >= 20).then_some(secret)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    /// `agy` の代わりに置くスクリプト。引数と作業ディレクトリを `agy.log` に残す。
    fn fake_agy(dir: &TempDir, version: &str, login: &str, usage: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.write(
            "agy",
            format!(
                "#!/bin/sh\necho \"$PWD $*\" >> \"$0.log\"\ncase \"$*\" in\n\
                 --version) echo {version} ;;\n\
                 'login --status') {login} ;;\n\
                 'usage --json') {usage} ;;\n\
                 *) exit 64 ;;\nesac\n"
            ),
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    fn agy_calls(dir: &TempDir) -> String {
        std::fs::read_to_string(dir.path().join("agy.log")).unwrap()
    }

    const SIGNED_IN: &str = "echo 'Signed in as you@example.com (Google OAuth).'";
    const SIGNED_OUT: &str =
        "echo \"Error: not signed in; run 'agy login' to sign in\" >&2; exit 1";
    /// `agy` を模したスクリプトが、混み合った環境でも終わる長さ。
    const AMPLE: Duration = Duration::from_secs(30);
    /// VS Code 系の起動コマンドは、版・commit・CPU の種類を 1 行ずつ返す。
    const IDE_VERSION: &str = "1.107.0; echo 0ee08df0; echo arm64";

    #[tokio::test]
    async fn agy_command_reports_each_group_after_checking_version_and_sign_in() {
        // `agy` 1.6.4 の実際の応答と同じ形。使い切った枠は 0 を省かずに返す。
        let output = json!({
            "status": "SUCCESS",
            "command": {"name": "usage", "data": {"groups": [
                {"name": "Gemini Models", "buckets": [{
                    "id": "gemini-weekly", "name": "Weekly Limit Remaining", "window": "weekly",
                    "remaining_fraction": 0, "reset_time": "2026-12-31T15:29:24Z"
                }]},
                {"name": "Claude and GPT models", "buckets": [
                    {"id": "other-weekly", "window": "weekly", "remaining_fraction": 0.75,
                     "reset_time": "2026-12-30T00:00:00Z"},
                    {"id": "other-5h", "window": "5h", "remaining_fraction": 0.5}
                ]},
                // 残量の無い枠だけの group は、0% と推測せずに飛ばす。
                {"name": "Shared pool", "buckets": [{"id": "pool", "window": "weekly"}]}
            ]}}
        });
        let dir = TempDir::new();
        dir.write("usage.json", output.to_string());
        let agy = fake_agy(&dir, "1.6.4", SIGNED_IN, "/bin/cat \"${0%/*}/usage.json\"");

        let rows = cli_fetch(&[agy], AMPLE).await.unwrap().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].group_label.as_deref(), Some("Gemini"));
        assert_eq!(rows[0].usage.email.as_deref(), Some("you@example.com"));
        let gemini = rows[0].usage.long.as_ref().unwrap();
        assert_eq!(gemini.kind, WindowKind::Weekly);
        assert_eq!(gemini.used_percent, Some(100.0));
        assert_eq!(
            gemini.resets_at.unwrap().to_rfc3339(),
            "2026-12-31T15:29:24+00:00"
        );
        assert_eq!(rows[1].group_label.as_deref(), Some("Claude&GPT"));
        let long = rows[1].usage.long.as_ref().unwrap();
        assert_eq!(long.used_percent, Some(25.0));
        let short = rows[1].usage.short.as_ref().unwrap();
        assert_eq!(short.kind, WindowKind::FiveHour);
        assert_eq!(short.used_percent, Some(50.0));

        // 起動元のディレクトリの設定を読ませないよう、必ず `/` で実行する。
        assert_eq!(
            agy_calls(&dir),
            "/ --version\n/ login --status\n/ usage --json\n"
        );
    }

    #[tokio::test]
    async fn agy_command_is_not_asked_for_usage_when_unsupported_or_signed_out() {
        // 古い版、版の分からない出力、版の表示の失敗では、`--version` より先へ進まない。
        for version in [
            "1.5.27",
            "0.99.99",
            "unknown",
            "",
            IDE_VERSION,
            "1.6.4; exit 1",
        ] {
            let dir = TempDir::new();
            let agy = fake_agy(&dir, version, SIGNED_IN, "echo '{}'");
            assert!(
                cli_fetch(&[agy], AMPLE).await.unwrap().is_none(),
                "{version}"
            );
            assert_eq!(agy_calls(&dir), "/ --version\n", "{version}");
        }
        // 未サインインなら、サインインの方法を添えた `agy` の文で失敗する。
        let dir = TempDir::new();
        let agy = fake_agy(&dir, "1.5.28", SIGNED_OUT, "echo '{}'");
        let error = cli_fetch(&[agy], AMPLE).await.unwrap_err().to_string();
        assert_eq!(
            error,
            "`agy login --status` failed: not signed in; run 'agy login' to sign in"
        );
        assert_eq!(agy_calls(&dir), "/ --version\n/ login --status\n");
    }

    #[tokio::test]
    async fn other_commands_named_agy_do_not_hide_the_supported_one() {
        let [ide, old, supported, unused] = std::array::from_fn(|_| TempDir::new());
        supported.write(
            "usage.json",
            r#"{"command": {"data": {"groups": [{"name": "Gemini Models", "buckets": [
                {"window": "weekly", "remaining_fraction": 0.25}]}]}}}"#,
        );
        let usage = "/bin/cat \"${0%/*}/usage.json\"";
        let candidates = [
            // 実行の許可が無いファイル。
            ide.write("broken/agy", "#!/bin/sh\necho 1.6.4\n"),
            fake_agy(&ide, IDE_VERSION, SIGNED_IN, usage),
            fake_agy(&old, "1.5.27", SIGNED_IN, usage),
            fake_agy(&supported, "1.5.28", SIGNED_IN, usage),
            fake_agy(&unused, "1.6.4", SIGNED_IN, usage),
        ];

        let rows = cli_fetch(&candidates, AMPLE).await.unwrap().unwrap();
        assert_eq!(
            rows[0].usage.long.as_ref().unwrap().used_percent,
            Some(75.0)
        );
        assert_eq!(agy_calls(&ide), "/ --version\n");
        assert_eq!(agy_calls(&old), "/ --version\n");
        assert!(agy_calls(&supported).ends_with("/ usage --json\n"));
        assert!(!unused.path().join("agy.log").exists());
    }

    fn oauth_rows() -> Vec<UsageRow> {
        vec![UsageRow {
            group_label: Some("OAuth".to_string()),
            usage: Usage::default(),
        }]
    }

    #[tokio::test]
    async fn a_stuck_agy_leaves_time_for_oauth() {
        let dir = TempDir::new();
        let agy = [fake_agy(&dir, "1.6.4", "exec /bin/sleep 30", "echo '{}'")];
        let started = Instant::now();
        let limit = Duration::from_millis(500);
        let deadline = started + OAUTH_RESERVE + limit;
        let rows = cli_or_oauth(&agy, deadline, || async { Ok(oauth_rows()) })
            .await
            .unwrap();
        assert_eq!(rows[0].group_label.as_deref(), Some("OAuth"));
        // すぐに失敗したのではなく、`agy` の持ち時間いっぱいまで待ってから進んだこと。
        assert!((limit..OAUTH_RESERVE).contains(&started.elapsed()));
    }

    #[tokio::test]
    async fn oauth_failures_do_not_replace_the_reason_from_agy() {
        let dir = TempDir::new();
        let agy = [fake_agy(&dir, "1.6.4", "exit 1", "echo '{}'")];
        let error = cli_or_oauth(&agy, Instant::now() + AMPLE, || async {
            bail!("OAuth refresh failed")
        })
        .await
        .unwrap_err();
        assert!(error.to_string().contains("agy login"), "{error:#}");

        // OAuth が応答しないときも、呼び出し側の JOB_DEADLINE を待たずに `agy` の理由を返す。
        let started = Instant::now();
        let deadline = started + Duration::from_millis(300);
        let error = cli_or_oauth(&agy, deadline, std::future::pending)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("`agy usage`"), "{error:#}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn temporary_oauth_errors_are_retried_without_running_agy_again() {
        let dir = TempDir::new();
        let agy = [fake_agy(&dir, "1.6.4", "exit 1", "echo '{}'")];
        let mut calls = 0;
        let mut unavailable_once = || {
            calls += 1;
            let first = calls == 1;
            async move {
                if first {
                    return Err(crate::http::retryable_error("HTTP 503".to_string()));
                }
                Ok(oauth_rows())
            }
        };
        let rows = cli_or_oauth(&agy, Instant::now() + AMPLE, &mut unavailable_once).await;
        assert_eq!(rows.unwrap()[0].group_label.as_deref(), Some("OAuth"));
        assert_eq!(agy_calls(&dir), "/ --version\n/ login --status\n");
        assert_eq!(calls, 2);

        // 使える `agy` が無いときは、やり直すかどうかを呼び出し側に任せる。
        let error = cli_or_oauth(&[], Instant::now() + AMPLE, || async {
            Err(crate::http::retryable_error("HTTP 503".to_string()))
        })
        .await
        .unwrap_err();
        assert!(crate::http::is_retryable(&error), "{error:#}");
    }

    #[tokio::test]
    async fn oauth_reports_a_missing_or_broken_token_file() {
        let api = crate::test_support::http_client();
        let error = oauth_fetch(&api, None).await.unwrap_err();
        assert_eq!(error.to_string(), "no ~/.gemini Antigravity token found");
        let dir = TempDir::new();
        let broken = dir.write("token.json", "{");
        let error = oauth_fetch(&api, Some(&broken)).await.unwrap_err();
        assert!(
            error.to_string().contains(&broken.display().to_string()),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn agy_command_failures_keep_the_reason() {
        for (usage, reason) in [
            (
                "echo 'Error: retrieving quota summary: offline' >&2; exit 1",
                "`agy usage --json` failed: retrieving quota summary: offline",
            ),
            // 警告と使い方に挟まれていても、理由の行だけを見せる。
            (
                "printf 'Warning: old\\nError: unknown flag\\nUsage: agy\\n' >&2; exit 2",
                "`agy usage --json` failed: unknown flag",
            ),
            (
                "echo offline >&2; exit 1",
                "`agy usage --json` failed: offline",
            ),
            ("exit 3", "`agy usage --json` failed: exit status: 3"),
            ("echo 'not json'", "parsing `agy usage` output"),
            (
                "echo '{\"status\":\"SUCCESS\"}'",
                "`agy usage` returned no quota data",
            ),
        ] {
            let dir = TempDir::new();
            let agy = fake_agy(&dir, "1.6.4", SIGNED_IN, usage);
            let error = cli_usage(&agy).await.unwrap_err();
            assert_eq!(error.to_string(), reason);
            // 同じ取得の中でやり直すと JOB_DEADLINE を使い切るので、再試行には回さない。
            assert!(!crate::http::is_retryable(&error), "{error:#}");
        }
        let missing = cli_usage(Path::new("/nonexistent/agy")).await.unwrap_err();
        assert!(
            missing.to_string().contains("/nonexistent/agy"),
            "{missing:#}"
        );
    }

    #[test]
    fn agy_is_searched_on_path_first_and_never_in_a_relative_directory() {
        let dir = TempDir::new();
        let home = dir.path().join("home");
        let installed = dir.write("home/.local/bin/agy", "");
        let first = dir.write("first/agy", "");
        let second = dir.write("second/agy", "");
        // 同名のディレクトリは実行ファイルではない。
        std::fs::create_dir_all(dir.path().join("shadow/agy")).unwrap();
        let path = std::env::join_paths(
            ["shadow", "first", "second", "first"].map(|name| dir.path().join(name)),
        )
        .unwrap();
        // 公式インストーラーの導入先は、PATH に無ければ最後に見る。
        assert_eq!(
            agy_candidates(None, Some(&path), Some(&home)),
            [first.clone(), second, installed.clone()]
        );
        for path in [None, Some(OsStr::new("")), Some(OsStr::new("/nonexistent"))] {
            assert_eq!(
                agy_candidates(None, path, Some(&home)),
                std::slice::from_ref(&installed)
            );
        }
        // PATH にもあれば、同じファイルを 2 度は試さない。
        let path = installed.parent().unwrap().as_os_str();
        assert_eq!(agy_candidates(None, Some(path), Some(&home)), [installed]);

        // 相対パスの要素は、実在しても起動元のディレクトリ次第で中身が変わるので使わない。
        let cwd = std::env::current_dir().unwrap();
        let root: PathBuf = cwd.components().skip(1).map(|_| "..").collect();
        let relative = root.join(first.parent().unwrap().strip_prefix("/").unwrap());
        assert!(relative.join("agy").is_file(), "{}", relative.display());
        assert!(agy_candidates(None, Some(relative.as_os_str()), None).is_empty());
        assert!(agy_candidates(None, None, None).is_empty());
    }

    #[test]
    fn configured_token_path_turns_the_agy_command_off() {
        let dir = TempDir::new();
        dir.write("home/.local/bin/agy", "");
        let home = dir.path().join("home");
        let mut cfg = AntigravityCfg::default();
        assert_eq!(agy_candidates(Some(&cfg), None, Some(&home)).len(), 1);
        cfg.token_path = Some("/nonexistent/token".to_string());
        assert!(agy_candidates(Some(&cfg), None, Some(&home)).is_empty());
    }

    #[test]
    fn agy_versions_compare_numerically() {
        assert_eq!(parse_version("1.6.4\n"), Some([1, 6, 4]));
        assert_eq!(parse_version("1.7.0-beta.1"), Some([1, 7, 0]));
        assert_eq!(parse_version("1.6"), None);
        assert_eq!(parse_version("agy 1.6.4"), None);
        assert_eq!(parse_version("1.107.0\n0ee08df0\narm64\n"), None);
        assert_eq!(parse_version("1.107.0-insider\n0ee08df0\narm64\n"), None);
        assert!(parse_version("1.10.0").unwrap() > CLI_MIN_VERSION);
        assert!(parse_version("1.5.27").unwrap() < CLI_MIN_VERSION);
    }

    #[tokio::test]
    async fn process_probe_captures_output_and_rejects_failure() {
        assert_eq!(
            command_stdout("/bin/echo", &["probe"], Duration::from_secs(3))
                .await
                .as_deref(),
            Some("probe\n")
        );
        assert!(
            command_stdout("/usr/bin/false", &[], Duration::from_secs(3))
                .await
                .is_none()
        );
        assert!(
            command_stdout("/nonexistent-ai-usage-command", &[], Duration::from_secs(3))
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn process_probe_timeout_does_not_block_the_runtime() {
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            command_stdout("/bin/sleep", &["30"], Duration::from_millis(50)),
        )
        .await
        .expect("探索コマンドが実行スレッドを塞いだ");
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn available_respects_explicit_disable_without_probing() {
        let cfg = AntigravityCfg {
            enabled: Some(false),
            ..Default::default()
        };
        assert!(!available(Some(&cfg)).await);
    }

    #[test]
    fn local_timeouts_leave_budget_for_the_oauth_fallback() {
        // local 経路は「速いか、すぐ諦めるか」でなければならない。ここが JOB_DEADLINE を
        // 食い尽くすと、応答しない language_server にぶら下がっただけで OAuth へ進めず、
        // 有効な token があるのに Antigravity 行が丸ごと error になる。
        // 定数を緩めるときはこの関係を壊していないか必ず確認すること。
        assert!(
            LOCAL_CONNECT_TIMEOUT <= LOCAL_REQUEST_TIMEOUT,
            "接続 deadline がリクエスト全体より長い"
        );
        assert!(
            LOCAL_REQUEST_TIMEOUT <= LOCAL_FETCH_TIMEOUT,
            "1 リクエストすら完了できない local 経路 deadline"
        );
        // local 経路が上限まで待たされても、`agy` のコマンド(実測で最長 10 秒)が終わり、OAuth の
        // 時間も残る。
        assert!(
            LOCAL_FETCH_TIMEOUT + Duration::from_secs(10) + OAUTH_RESERVE <= FETCH_TIMEOUT,
            "応答しない language_server のせいで、後続の経路が時間切れになる"
        );
        assert!(
            FETCH_TIMEOUT < crate::JOB_DEADLINE,
            "JOB_DEADLINE が先に来て、`agy` の理由が残らない"
        );
    }

    #[test]
    fn parses_local_summary_into_groups() {
        let v = json!({"response": {"groups": [
            {"displayName": "Gemini Models", "buckets": [
                {"bucketId": "gemini-weekly", "window": "weekly",
                 "remainingFraction": 0.9637, "resetTime": "2026-06-19T05:06:39Z"}]},
            {"displayName": "Claude and GPT models", "buckets": [
                {"bucketId": "3p-weekly", "window": "weekly",
                 "remainingFraction": 1.0, "resetTime": "2026-06-21T06:34:44Z"}]}
        ]}});
        let rows = parse_summary(&v, Some("e@x.test".into()), Some("Pro".into())).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].group_label.as_deref(), Some("Gemini"));
        let w = rows[0].usage.long.as_ref().unwrap();
        assert_eq!(w.kind, WindowKind::Weekly);
        assert!(
            (w.used_percent.unwrap() - 3.63).abs() < 0.05,
            "got {}",
            w.used_percent.unwrap()
        );
        assert_eq!(rows[0].usage.email.as_deref(), Some("e@x.test"));
        assert_eq!(rows[0].usage.plan.as_deref(), Some("Pro"));
        assert_eq!(rows[1].group_label.as_deref(), Some("Claude&GPT"));
        assert_eq!(rows[1].usage.long.as_ref().unwrap().used_percent, Some(0.0));
    }

    #[test]
    fn oauth_buckets_pick_most_constrained() {
        let v = json!({"buckets": [
            {"modelId": "gemini-2.5-pro", "remainingFraction": 1.0,
             "resetTime": "2026-06-15T06:28:32Z"},
            {"modelId": "gemini-2.5-flash", "remainingFraction": 0.4,
             "resetTime": "2026-06-15T06:28:32Z"}
        ]});
        let rows = parse_buckets(&v).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].group_label.as_deref(), Some("Gemini"));
        let w = rows[0].usage.short.as_ref().unwrap();
        assert_eq!(w.kind, WindowKind::Daily);
        assert!(
            (w.used_percent.unwrap() - 60.0).abs() < 0.01,
            "got {}",
            w.used_percent.unwrap()
        );
    }

    #[test]
    fn oauth_buckets_pick_most_constrained_from_nested_remaining() {
        let v = json!({"buckets": [
            {"modelId": "gemini-2.5-pro", "remaining": {"remainingFraction": 0.2},
             "resetTime": "2026-06-15T06:28:32Z"},
            {"modelId": "gemini-2.5-flash", "remaining": {"remainingFraction": 0.9},
             "resetTime": "2026-06-15T06:28:32Z"}
        ]});
        let rows = parse_buckets(&v).unwrap();
        let w = rows[0].usage.short.as_ref().unwrap();
        assert_eq!(w.kind, WindowKind::Daily);
        // nested 形でも 0.2 = 80% used の bucket を代表値にする。
        assert!(
            (w.used_percent.unwrap() - 80.0).abs() < 0.01,
            "expected nested most constrained bucket, got {}",
            w.used_percent.unwrap()
        );
    }

    #[test]
    fn weekly_vs_short_window() {
        assert!(is_weekly(&json!({"window": "weekly"})));
        assert!(is_weekly(&json!({"bucketId": "gemini-weekly"})));
        assert!(!is_weekly(&json!({"bucketId": "gemini-5h"})));
    }

    #[test]
    fn weekly_detection_is_case_insensitive_on_every_field() {
        // v1internal は版ごとに表記が動く。window / bucketId / displayName のどれで
        // 来ても、大文字混じりで判定が崩れない(bucketId だけ素で比較していた退行の回帰)。
        assert!(is_weekly(&json!({"window": "WEEKLY"})));
        assert!(is_weekly(&json!({"bucketId": "GeminiWeeklyQuota"})));
        assert!(!is_weekly(&json!({"bucketId": "Gemini5H"})));
        assert!(!is_weekly(&json!({"bucketId": "GeminiFiveHour"})));
        assert!(is_weekly(&json!({"displayName": "Weekly limit"})));
    }

    #[test]
    fn weekly_falls_back_to_reset_distance_when_no_label_matches() {
        // ラベルが一切手がかりにならないときだけ、reset までの距離(8h 超)で判定する。
        let soon = (Utc::now() + chrono::Duration::hours(2)).to_rfc3339();
        let far = (Utc::now() + chrono::Duration::days(3)).to_rfc3339();
        assert!(!is_weekly(&json!({"resetTime": soon})));
        assert!(is_weekly(&json!({"resetTime": far})));
        // 手がかりも reset も無ければ週次側に倒す(長期スロットの方が誤りが目立たない)。
        assert!(is_weekly(&json!({})));
    }

    #[test]
    fn bucket_to_window_reads_nested_remaining_shape() {
        // AGENTS.md にある `{remaining:{remainingFraction}}` 形を読めること。
        let b = json!({
            "remaining": {"remainingFraction": 0.2},
            "resetTime": "2026-06-15T06:28:32Z"
        });
        let w = bucket_to_window(&b, WindowKind::Weekly).unwrap();
        assert!(
            (w.used_percent.unwrap() - 80.0).abs() < 0.01,
            "used should be 80% got {}",
            w.used_percent.unwrap()
        );
    }

    #[test]
    fn missing_remaining_fraction_does_not_fabricate_zero_percent() {
        // 利用率が欠落した応答を「残量 100% = 使用率 0%」と誤表示しない。
        let oauth = json!({"buckets": [
            {"modelId": "gemini", "resetTime": "2026-06-15T06:28:32Z"}
        ]});
        assert_eq!(
            parse_buckets(&oauth).unwrap_err().to_string(),
            "retrieveUserQuota returned no usable buckets"
        );

        let local = json!({"groups": [
            {"displayName": "Gemini Models", "buckets": [
                {"window": "weekly", "resetTime": "2026-06-19T05:06:39Z"}
            ]}
        ]});
        assert_eq!(
            parse_summary(&local, None, None).unwrap_err().to_string(),
            "quota summary has no usable groups"
        );
        assert!(bucket_to_window(&json!({}), WindowKind::Weekly).is_none());
    }

    #[test]
    fn bucket_reset_accepts_epoch_seconds() {
        let numeric = bucket_reset(&json!({"resetTime": 1_700_000_000_i64})).unwrap();
        assert_eq!(numeric.timestamp(), 1_700_000_000);

        let string = bucket_reset(&json!({"resetTime": "1700000001"})).unwrap();
        assert_eq!(string.timestamp(), 1_700_000_001);
    }

    #[test]
    fn parse_summary_picks_most_constrained_when_same_window_repeats() {
        // 同一 group 内に weekly bucket が複数あるとき、最も制約の厳しい
        // (= remainingFraction の小さい)bucket が採用されること。
        let v = json!({"response": {"groups": [
            {"displayName": "Gemini Models", "buckets": [
                {"bucketId": "loose-weekly", "window": "weekly",
                 "remainingFraction": 0.9, "resetTime": "2026-06-19T05:06:39Z"},
                {"bucketId": "tight-weekly", "window": "weekly",
                 "remainingFraction": 0.2, "resetTime": "2026-06-19T05:06:39Z"}
            ]}
        ]}});
        let rows = parse_summary(&v, None, None).unwrap();
        let w = rows[0].usage.long.as_ref().unwrap();
        // 0.2 = 80% used が採用される(0.9 = 10% used が後勝ちで上書きされる旧バグの再現確認)。
        assert!(
            (w.used_percent.unwrap() - 80.0).abs() < 0.01,
            "expected 80% (most constrained), got {}",
            w.used_percent.unwrap()
        );
    }

    #[test]
    fn group_label_shortening() {
        assert_eq!(short_group_label("Gemini Models"), "Gemini");
        assert_eq!(short_group_label("Claude and GPT models"), "Claude&GPT");
        assert_eq!(short_group_label("Other Models"), "Other");
    }

    #[test]
    fn expiry_both_shapes() {
        assert_eq!(
            parse_expiry(&json!({"expiry_date": 1_700_000_000_000_i64})),
            1_700_000_000
        );
        assert!(parse_expiry(&json!({"expiry": "2026-06-12T15:06:32.244434+09:00"})) > 0);
        assert_eq!(parse_expiry(&json!({})), 0);
    }

    #[test]
    fn token_files_of_both_shapes_load_and_incomplete_ones_name_the_missing_field() {
        let dir = TempDir::new();
        let nested = json!({"token": {
            "access_token": "nested-access",
            "refresh_token": "nested-refresh",
            "expiry": "2026-06-12T15:06:32Z",
        }});
        let flat = json!({
            "access_token": "flat-access",
            "refresh_token": "flat-refresh",
            "expiry_date": 1_700_000_000_000_i64,
        });
        let nested = load_token(&dir.write("nested", nested.to_string())).unwrap();
        assert_eq!(nested.access, "nested-access");
        assert_eq!(nested.refresh, "nested-refresh");
        assert_eq!(nested.expiry, 1_781_276_792);
        let flat = load_token(&dir.write("flat", flat.to_string())).unwrap();
        assert_eq!(flat.access, "flat-access");
        assert_eq!(flat.refresh, "flat-refresh");
        assert_eq!(flat.expiry, 1_700_000_000);

        for (document, reason) in [
            (r#"{"refresh_token":"r"}"#, "token has no access_token"),
            (
                r#"{"token":{"access_token":"a"}}"#,
                "token has no refresh_token",
            ),
            // 書き込みの途中で空になったファイル。
            ("", "EOF"),
        ] {
            let error = load_token(&dir.write("broken", document)).err().unwrap();
            assert!(error.to_string().contains(reason), "{document}: {error:#}");
        }
        assert!(load_token(&dir.path().join("missing")).is_err());
    }

    #[test]
    fn configured_token_path_is_used_even_when_it_does_not_exist() {
        // 打ち間違えたパスを黙って既定の場所に読み替えると、別のアカウントを表示しかねない。
        let cfg = AntigravityCfg {
            token_path: Some("/nonexistent/token".to_string()),
            ..Default::default()
        };
        assert_eq!(
            token_path(Some(&cfg)),
            Some(PathBuf::from("/nonexistent/token"))
        );
    }

    #[test]
    fn local_process_parser_extracts_csrf_and_accepts_tokenless_cli() {
        let output = "\
101 /Applications/Antigravity.app/Contents/Resources/app/language_server_macos_arm --csrf_token app-secret\n\
202 /usr/local/bin/agy\n\
303 /tmp/antigravity/language-server --csrf_token=ide-secret\n\
304 /Applications/Antigravity IDE.app/Contents/Resources/language_server_macos --csrf_token spaced-secret\n\
404 /tmp/language_server --other-flag value\n\
505 /tmp/unrelated --csrf_token ignored\n\
606 /tmp/language_server --csrf_token other-product\n";
        assert_eq!(
            parse_local_processes(output),
            vec![
                LocalProcess {
                    pid: 101,
                    csrf_token: Some("app-secret".to_string()),
                },
                LocalProcess {
                    pid: 202,
                    csrf_token: None,
                },
                LocalProcess {
                    pid: 303,
                    csrf_token: Some("ide-secret".to_string()),
                },
                LocalProcess {
                    pid: 304,
                    csrf_token: Some("spaced-secret".to_string()),
                },
            ]
        );
    }

    #[test]
    fn parse_listen_ports_takes_loopback_only() {
        // lsof のヘッダ行は捨て、127.0.0.1 / [::1] の待受だけを採用する。
        // ワイルドカード待受(`*:8080`)や非 loopback の LISTEN は language_server ではない。
        let lsof = "\
COMMAND     PID USER   FD   TYPE             DEVICE SIZE/OFF NODE NAME\n\
language_   101  you   30u  IPv4 0x1111111111111111      0t0  TCP 127.0.0.1:52847 (LISTEN)\n\
language_   101  you   31u  IPv6 0x2222222222222222      0t0  TCP [::1]:52848 (LISTEN)\n\
language_   101  you   32u  IPv4 0x3333333333333333      0t0  TCP *:8080 (LISTEN)\n\
language_   101  you   33u  IPv4 0x4444444444444444      0t0  TCP 192.168.1.9:9000 (LISTEN)\n";
        assert_eq!(parse_listen_ports(lsof), vec![52847, 52848]);
    }

    #[test]
    fn parse_listen_ports_handles_empty_and_header_only_output() {
        // プロセスが待受を持たないと lsof は何も出さない(ヘッダすら出ない)。
        assert!(parse_listen_ports("").is_empty());
        assert!(
            parse_listen_ports("COMMAND PID USER FD TYPE DEVICE SIZE/OFF NODE NAME\n").is_empty()
        );
    }

    #[test]
    fn process_arg_rejects_missing_value() {
        assert_eq!(
            process_arg("server --csrf_token --next value", "--csrf_token"),
            None
        );
        assert_eq!(process_arg("server --csrf_token=", "--csrf_token"), None);
    }

    #[test]
    fn token_expiry_saturates_for_extreme_values() {
        let token = |expiry| Token {
            access: String::new(),
            refresh: String::new(),
            expiry,
        };
        assert_eq!(token(i64::MIN).expires_in(), i64::MIN);
        assert!(token(i64::MAX).expires_in() > 0);
    }

    #[test]
    fn extracts_oauth_client_from_js() {
        let js = r#"x({clientId:"1071006060591-abc123.apps.googleusercontent.com",clientSecret:"GOCSPX-0123456789012345678901234567"})y"#;
        assert_eq!(
            find_client_id(js).as_deref(),
            Some("1071006060591-abc123.apps.googleusercontent.com")
        );
        assert_eq!(
            find_secret(js).as_deref(),
            Some("GOCSPX-0123456789012345678901234567")
        );
    }

    #[test]
    fn user_identity_reads_wrapped_and_flat_shapes() {
        // Connect-RPC の wrapper 付き ({"response":{"userStatus":{...}}}) を読める。
        let wrapped = json!({"response": {"userStatus": {
            "email": "u@x.test",
            "planStatus": {"planInfo": {"planName": "Pro"}}
        }}});
        assert_eq!(
            user_identity(&wrapped),
            (Some("u@x.test".into()), Some("Pro".into()))
        );

        // wrapper 無しの top-level `userStatus` 形も従来どおり読める。
        let flat = json!({"userStatus": {
            "email": "v@x.test",
            "planStatus": {"planInfo": {"planName": "Team"}}
        }});
        assert_eq!(
            user_identity(&flat),
            (Some("v@x.test".into()), Some("Team".into()))
        );

        // userStatus キーが無い最外殻フラット形は email/plan を直接読む(全体に fallback)。
        let bare = json!({"email": "w@x.test"});
        assert_eq!(user_identity(&bare), (Some("w@x.test".into()), None));

        // email も plan も無ければ両方 None。
        assert_eq!(user_identity(&json!({})), (None, None));
    }
}
