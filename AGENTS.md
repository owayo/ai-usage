# AGENTS.md

Working notes for `ai-usage`. See `README.md` for the user-facing overview.

## What it does

macOS CLI that decrypts each Chrome profile's cookies (via the "Chrome Safe
Storage" Keychain key) and reports Claude, Codex, and PixelLab usage limits —
typed 5-hour / daily / weekly / monthly windows plus reset times — for every
signed-in profile. Claude and Codex rows also carry the remaining manual usage
resets and their expiry times. Antigravity (Google's `agy`) and Grok (xAI's
`grok` CLI) are fetched via OAuth alongside them. The `--tui` dashboard also
shows this Mac's disk usage at the bottom, and `--disk` prints it on its own.

## Source map

| File | Role |
|------|------|
| `src/profiles.rs` | Chrome profile discovery (`Local State`). |
| `src/cookies.rs`  | macOS `v10` cookie decryption. |
| `src/http.rs`     | `wreq` client with Chrome TLS/HTTP2 emulation (Cloudflare), deadlines, and shared transient-failure classification. |
| `src/jwt.rs`      | Unverified JWT payload decoding (`claims`), shared by the Codex account id, Grok expiry, and PixelLab expiry/email readers. |
| `src/claude.rs` / `src/codex.rs` / `src/antigravity.rs` / `src/pixellab.rs` / `src/grok.rs` | Per-provider usage fetchers (Claude/Codex also parse manual resets). |
| `src/model.rs`    | `Provider` / `Usage` / `Window` / `WindowKind` / `ManualReset` / `ResetKind` data model. |
| `src/config.rs`   | `~/.config/ai-usage/config.toml` (profiles, global provider exclusions, Antigravity/Grok tables, `[tui]` disk settings), `BrowserWants` set operations, and `expand_home` for configured paths. |
| `src/sort.rs`     | `SortKey` (`--sort`) and its value names (`as_arg`), shared by CLI and renderers. The per-mode default (`weekly-reset` only for `--tui`) is resolved by `Cli::sort_key` in `lib.rs`. |
| `src/report.rs`   | JSON DTO (shared by `--json` output and `--input` cache). |
| `src/cache.rs` | Per-source usage cache (120 s by default), credential fingerprints, process locks, and atomic writes. |
| `src/diagnostics.rs` | Warning delivery: stderr for normal commands, a shared queue while the TUI draws. |
| `src/disk.rs` / `src/disk/macos.rs` | Disk data for the TUI panel and `--disk`: Finder-style capacity (`Volume`), target lists (`targets` for the TUI and the default `--disk` list, `listed_targets` for `--mount`), detached reader threads (`spawn_reader`, which reports a reader panic as a failed read), the TUI `Monitor`, and the one-shot `snapshot` that `--disk` waits on for at most `OVERDUE`. `macos.rs` holds the only `unsafe` code (mount table via `getfsstat`, NSURL key constants). |
| `src/render.rs`   | Shared row resolution (display name, active highlight), JSON output, and `write_stdout`; re-exports the renderers. |
| `src/render/disk.rs` | Disk rows shared by the TUI panel and `--disk`: bar cells, percentage, size breakdowns, and status text as `(text, Paint)` segments; the `--disk` text output and `--disk --json` (schema version 1). |
| `src/render/sort.rs` / `src/render/table.rs` / `src/render/statusline.rs` | Row sorting (`SortableRow`), human table, compact statusline. |
| `src/render/manual_resets.rs` | Manual-reset summaries shared by the table's **Weekly resets** column, the statusline `↻` suffix, and the TUI lines. Only resets that restore the weekly window (`full` and `weekly`, per `ResetKind::restores_weekly_window`) are counted, as one number without a kind label (`TuiResetLine` keeps each expiry apart so the TUI can color its date). |
| `src/render/palette.rs` | Colors shared by the statusline and the TUI: `Paint` (foreground + bold), the four-step `Level` scale, `LABEL` / `MUTED` / `ALERT`, the provider marker and brand RGB (also used by the table), and the reset-countdown and manual-reset-deadline colors. The statusline converts a `Paint` to ANSI SGR (`--disk` reuses that conversion), the TUI to a ratatui `Style`. |
| `src/render/tui.rs` / `src/render/tui/disk.rs` | TUI event loop and layout; the disk panel's placement and the bar width and text detail chosen for the terminal width. |
| `src/lib.rs`     | CLI, config-row binding and provider resolution, concurrent fetch, and the `--disk` branch with its target resolution. |
| `src/test_support.rs` | Helpers shared by the unit tests (`#[cfg(test)]` only): a self-deleting temporary directory, a loopback HTTP server with canned responses, and a client that ignores proxies. |

## Transient failures vs auth failures

`http.rs` marks recoverable failures by wrapping them in a private
`RetryableHttpError` and exposes `is_retryable()`; `lib.rs` retries only those.
Provider modules that refresh a token on 401/403 (`pixellab.rs`, `grok.rs`) must
consult `is_retryable()` **before** matching on the message text. The Cloudflare
challenge string is literally `Cloudflare challenge (HTTP 403). …`, so a naive
`contains("HTTP 403")` classifies a transient block as an expired session: it
burns a rotation-tracked refresh token, replaces the retryable marker with a
non-retryable refresh error (killing the backoff retries), and reports
"Re-run `grok login`" for what was a temporary block. Keep the marker check
first in any new `is_auth_error`.

Related: the whole tool is read-only with respect to credentials — it never
writes a rotated refresh token back to the Chrome cookie or `auth.json`. Each
`fetch` therefore refreshes **at most once** — `pixellab.rs`, `grok.rs`, and
`antigravity.rs` all gate their post-401 retry behind a `refreshed` flag — so the
stored token stays at most one generation behind.

That guarantee only holds if the *retry loop* cannot re-enter a fetch that has
already sent a refresh. `fetch_with_retry` re-runs the whole provider `fetch`,
which re-reads the unchanged cookie / `auth.json` and would put the same stale
refresh token back on the wire — and a refresh whose response never arrived may
well have rotated server-side (one request may burn the full 10 s
`REQUEST_TIMEOUT`, so a backoff retry lands outside Supabase's default reuse
grace). `http::no_retry_after_refresh` therefore strips the retryable marker
from every error raised once a refresh has been sent, folding the chain into a
single message with `{:#}` so the cause still reaches the user. Losing one row
to a transient failure is cheaper than burning a token family that has reuse
detection. Any new provider that refreshes must route its post-refresh errors
through the same helper.

## Degrading instead of failing

Chrome discovery failure is not fatal outside the Chrome-centric information
modes. `--list-profiles` / `--init-config` still return the error, but a normal
run reports `skipping Chrome profiles: …` on stderr and continues with zero
browser profiles, so the OAuth-only providers (Antigravity, Grok) still render.
Before this, a machine without Chrome produced output only when `--only
antigravity` / `--only grok` was passed — the `needs_profile_discovery()` bypass
existed but auto mode failed hard.

The Keychain is treated the same way. `chrome_jobs` needs the "Chrome Safe
Storage" secret before it can decrypt any cookie, so declining the macOS prompt
fails the entire call — and used to take Antigravity / Grok down with it even
though neither reads a cookie. `chrome_jobs_or_degrade` turns that into the same
`skipping Chrome profiles: …` warning **only while an OAuth provider is still in
the run**; when Chrome is the only target the original error survives, because
that is the one telling the user to approve the prompt and retry.

Cookie-store discovery distinguishes a missing store from a failed filesystem
probe. `profiles::cookies_db` returns `Ok(None)` only for absence; permission
errors and other probe failures retain the path and OS cause. Never fall back
to legacy `Cookies` when `Network/Cookies` cannot be checked. Normal collection
warns through `Diagnostics` and skips only the affected profile, once per
directory per collection; other Chrome profiles and OAuth providers continue.
Targets with no wanted providers are skipped before any cookie-store access.
`--list-profiles` and `--init-config` return probe errors instead of claiming
there is no store or writing an incomplete config.

`config::load` degrades to auto mode on any unreadable config, but only stays
silent for "the *default* path does not exist". An explicitly passed `--config`
that is missing, a directory, or unreadable is reported on stderr, so a typo
does not masquerade as "my config is being ignored".

## Build / check

Development commands are the Makefile targets (`make` lists them); tool
versions are pinned in `mise.toml`, and every target runs cargo through
`mise exec` with `--locked`. `make setup` installs both the Rust toolchain and
CMake pinned in `mise.toml`; `make deps` also ensures that CMake is available for
the BoringSSL build inside `wreq`. Only `SYSTEM_TOOLS=1` uses the tools on `PATH`
and falls back to Homebrew for a missing CMake.
`make ci` is exactly what CI runs: `make check` (rustfmt check + clippy
`-D warnings`) then `make test`. Other targets: `make build` · `make release` ·
`make install` (default `INSTALL_PATH` is `/usr/local/bin`).

If the BoringSSL build stops because the C compiler "is not able to compile a simple
test program" and the log shows `No version is set for shim: gmake`, CMake found the mise
shim of a `make` that this project does not pin. Give the shim a default with
`mise use -g make@<version>`, or remove mise's `shims` directory from `PATH` for the build.
CMake caches the path it found, so run `cargo clean -p btls-sys` before retrying.

Each module ships unit tests next to its source (`#[cfg(test)] mod tests`),
covering pure logic: cookie decryption round-trips and malformed schema-v24
prefix rejection, live WAL visibility through read-only Cookie DB access, exact provider-domain
filtering, numeric session-cookie chunk name matching (`.0`, `.1`, ...)
(`cookies.rs`), Chrome profile discovery / cookie-store precedence, plus the
`Local State` failure modes (missing file, malformed JSON, absent or non-object
`profile.info_cache`, non-string profile names)
(`profiles.rs`), org/window parsing plus duration-based (not position-based)
primary/secondary window classification with its 8-hour, 2-day and 14-day
boundaries, the single 30-day window of ChatGPT Free / Go, the
position fallback taken when `limit_window_seconds` is absent or null, and the
rule that an unparsable window never overwrites an already-filled slot
(`claude.rs`/`codex.rs`), TOML config
loading including explicit-path and invalid-file fallbacks, and
`BrowserWants` (`config.rs`), display-name and active-row resolution including
malformed provider-email fallback (missing/empty/duplicate `@` separators)
(`render.rs`), row sorting (`render/sort.rs`), table bar/humanize formatting
(`render/table.rs`), statusline gauge/duration formatting including the
"any non-zero usage lights at least one block" rule, golden colored lines pinned
byte for byte, provider-aware
monthly reset thresholds for legacy caches, and display-width name padding
(over-long / exactly-fitting / full-width names) (`render/statusline.rs`),
Antigravity quota parsing including nested/flat
`remainingFraction`, missing-quota rejection, ISO-8601 and epoch-second
`resetTime`, case-insensitive weekly detection across `window` / `bucketId` /
`displayName` with its reset-distance fallback,
app/IDE CSRF process-argument extraction, overflow-safe token expiry,
the local and command timeout budgets that keep the OAuth fallback reachable,
loopback-only `lsof` listen-port parsing, the `agy` command path driven by a fake
`agy` script (version and sign-in checks before the usage command, other commands
named `agy`, the time left for OAuth, its retries, and the reason shown when it fails
too, a `PATH` lookup that skips relative directories), plus wrapped/flat
`GetUserStatus` shapes (`antigravity.rs`), PixelLab Supabase cookie parsing
(legacy JSON-array + `base64-…` unpadded Base64URL object forms + standard-Base64
compatibility + `.0/.1` chunk join), overflow-safe JWT `exp` /
`email` extraction, `/get-account-data` + `/get-subscription` folding into the
typed monthly long slot with `generation_reset_date` (`pixellab.rs`), overflow-safe
Grok token expiry and newest-usable multi-entry auth selection (`grok.rs`),
auth-vs-retryable classification driven by the real Cloudflare-challenge string
(`pixellab.rs` / `grok.rs`), report-DTO
building with reset-countdown clamping and old-cache compatibility (`report.rs`),
retryable HTTP marker/status classification including response-body failures,
GET/POST `408` / `429` / `5xx` handling, and post-refresh marker stripping that
keeps the original message
(`http.rs`), TOML-value escaping, provider resolution, Chrome-discovery
bypass for cached / OAuth-only modes, target building across the
`--profile` / config / auto-discovery precedence, statusline hide resolution,
empty-string `CLAUDE_CONFIG_DIR` / `NO_COLOR` handling (both mean "unset", so a
`FOO=` in the environment neither redirects the config path to the cwd nor drops
colours), and the Chrome-failure degradation that spares OAuth providers
(`lib.rs`).
Drive the network paths via `make build` + a real run.

Additional regression coverage checks emoji/grapheme padding, table color suppression,
subsecond Grok credential ordering, duplicate profile selection, and asynchronous probe
timeouts. `tests/statusline_cache.rs` exercises the real CLI with isolated fixtures:
cached provider filtering and hide precedence, explicit config creation and preservation,
end-to-end `--init-config` generation from cookie stores (parsed back as TOML), and a
stdout pipe whose reader is already closed (broken pipe ends quietly with status 0).

Later additions cover manual-reset parsing (Claude grants: empty, unknown scopes, missing
`clears`, a `5h` entry only for a live five-hour grant, the `full ?` fallback, and
model-launch grants that are `fable` by `gives_back_weekly` with or without `five_hour`,
ignoring `type` and still counted when `usable_now` is false; Codex
credits: duplicate ids, missing status) and rendering (year display, failed
rows, zero counts and rows with nothing left being omitted, the table column, the `↻`
column staying aligned with `--reset-at`, only the weekly-restoring kinds being counted —
`full` and `weekly` added into one number without a kind label, `fable` / `5h` / `other`
hidden, and rows or tables holding only hidden kinds getting no `↻` and no column — and
paused grants listed after the available ones), per-provider
config rows under `--profile` / `--only` (`lib.rs`), `jwt::claims` with padded/unpadded
payloads, `config::expand_home`, `cookies::load` end to end (schema v24 hash stripping,
older schemas, unrelated hosts, a path with space/`?`/`#`), and `http.rs` response
classification against a local `std::net::TcpListener` HTTP/1.1 server (retryable 503 /
429 / connection closed before responding or partway through the body / Cloudflare
challenge vs. non-retryable 401 / malformed JSON, plus the headers sent). Those HTTP tests
build their client with `no_proxy()` so a system proxy cannot intercept loopback requests,
and they keep each listener bound for the whole test so a parallel test cannot take over
its port. The server and the client live in `src/test_support.rs`; use them, and its
`TempDir`, for new tests that need HTTP or files.

The same helpers drive the Grok refresh (token rotation, the new expiry, and which
failures ask for a new login) and the search for a refusal at the end of the CLI log.
`lib.rs` also tests that a run ends early only when every provider is excluded, that a
cached report names its file when it cannot be read (with the cause first when an open
TUI rereads it, because its one-line header is cut off at the right), that only transient
failures are retried, and that one broken cookie store does not hide the others. The TUI
key handling is tested through `App::handle_key` without a terminal. The CLI tests add
`--debug` (stderr only), the default config path under `XDG_CONFIG_HOME`, the modes that
fail without Chrome, and `--tui` without a terminal.

The disk panel adds capacity normalization (important-usage capacity of `0`, missing,
or above the total falls back to plain free space with an unknown purgeable size; a
skewed reading below free is raised to free), target lists (startup disk first,
duplicates and `/` dropped), the `Monitor` (one reader per volume while a read hangs,
the next read only `INTERVAL` after completion, stale values kept on failure but dropped
for unmounted or network volumes, a panicking reader reported as a failed read and
retried), the real mount table and startup-disk query (`disk.rs` / `disk/macos.rs`), the
shared row pieces: bar cells that always fill the width and keep small non-zero used /
free parts visible, `0%` / `100%` only at exact extremes, decimal units, the 80/90/95%
levels, and capped name widths (`render/disk.rs`), and the panel: placement thresholds,
width-dependent detail text and bar widths, one shared bar width per panel, stale /
`no response` / `unavailable` rows, colors, and the TUI layout at 9–24 rows
(`render/tui/disk.rs`, `render/tui.rs`).

`--disk` adds `--mount` target lists (given order, `/` as the startup disk anywhere in the
list, duplicates after normalization dropped) and `snapshot` (one deadline shared by all
volumes even with several stuck reads, results kept in target order, a reader panic
reported as a failure, an immediate return when every volume has answered or there is
nothing to read) in `disk.rs`; golden text with and without color, control characters
replaced by spaces, and the JSON shape (every key in every state, exact bytes, an
unrounded `used_percent`, `null` versus a measured `0` for purgeable space) in
`render/disk.rs`; a TUI row drawn with a 20-cell bar that must equal the `--disk` line
byte for byte, colors included (`render/tui/disk.rs`); and the clap rules (conflicting
modes, `--mount` requiring `--disk`, empty `--mount`, usage-only options accepted) plus
target resolution that never reads the config with `--mount` (`lib.rs`).
`tests/disk.rs` runs the real CLI on macOS: `--disk --json --mount / --mount <missing>`
next to usage-only options (no stderr, no cache directory created), targets from
`[tui].disk_mounts` with `[tui].disk = false`, `--no-color` / `NO_COLOR` / default
colors, usage errors with status 2, and a closed stdout pipe.

Color coverage pins the shared scale with literal values: usage levels at 60/80/90%
with bold percentages from 80%, exclusive reset-countdown thresholds, the seven-day
manual-reset boundary, and provider markers (`render/palette.rs`), plus the SGR byte
format and golden lines for rows that cannot show a `--reset-at` date
(`render/statusline.rs`). The TUI checks each span and the rendered `TestBackend` cells
(bold only on high percentages, no style on parent lines, nothing under `--no-color`,
redraws that leave no stale color or bold behind), the disk panel checks each bar
segment's color, and `render/color_parity.rs` renders the same accounts through the
statusline and the TUI to confirm that shared text carries the same color. The disk rows
get the same check against `--disk` in `render/tui/disk.rs`.

Unknown-usage and Grok Free coverage: `build_usage` drops the period-only window only
when `subscriptionTier` is an explicit `null` and `creditUsagePercent` is absent (an
explicit `0` is kept; a paid tier or a missing tier field keeps the unknown window), using
the real Free credits shape (`grok.rs`). `usage unknown` fills the bar-and-percentage
width, shrinks to `unknown` below 13 cells, and never contains `░` or `%` (`render.rs`);
the TUI keeps `reset` in the same column as a row with a bar, and the table writes
`1w usage unknown  · in 5d 0h` (`render/tui.rs`, `render/table.rs`). A successful
statusline row without windows spans both slots (with and without `--compact` /
`--reset-at`), puts the refusal right after `usage unknown`, and keeps the `↻` column of
failed rows (`render/statusline.rs`, golden bytes included). The refusal record uses
`REFUSAL` (178) and never `ALERT` in the TUI spans, the statusline golden lines, and
`render/color_parity.rs`; the table paints the record yellow, keeps a real short window
and adds the record on a second line of an uncolored cell (checked on styled output, so a
90% window cannot turn the record red); a record older than 24 hours disappears while the
usage stays unknown.

Sort coverage pins the per-mode `--sort` default (`weekly-reset` only for `--tui`, with or
without `--input`; an explicit value wins in every mode; the field stays `None` when the
option is omitted) in `lib.rs`, and `SortKey::as_arg` against clap's value names in
`sort.rs`. `render/tui.rs` checks that the TUI lists accounts in the same order as the
statusline's `sorted_refs` call (monthly windows ranked as long windows, rows without a
reset time or with a failed fetch last, `--sort provider` keeping the fetch order), that
the list title names the order, and that a refresh keeps the account at the top while
scrolled (the top position stays at the top, a vanished account clamps the position, and
accounts sharing a Chrome profile name are told apart by `profile_email`).

## 保守時に維持する動作

- PixelLab の `imageGenerated` が欠落・null・数値以外の場合は、使用率を `None` とする。生成上限が分かる月次枠とリセット時刻は残し、実測の0%と区別する。
- 使用率が不明な枠 (`used_percent` が `None`) は、TUI・statusline・テーブルのどれでも空のバーや `--%` で描かず、`usage unknown` と書く (statusline は `1w usage unknown        5d03h`、テーブルは `1w usage unknown  · in 5d`)。空のバーは実測の0%と見分けられない。TUI と statusline では、バーと使用率の幅まで空白で埋め、後ろの `reset …` や残り時間の位置を揃える。TUI の欄が13セルに満たない狭い端末では `unknown` に縮める。文字は、TUI と statusline では `MUTED`、テーブルでは暗い灰色にする。
- 枠が1つも無いまま取得に成功した行は、statusline で2つの枠の欄をまとめて1つの `usage unknown` にし、空のゲージ2つと `--` を並べない。Grok の拒否の記録があれば `usage unknown` のすぐ後ろに続け (`usage unknown  24h grok-4.7 refused 2h ago`)、右端まで離さない。後ろの `↻` が他の行と同じ列から始まるよう、2枠分の幅 (`--reset-at` では日時の17桁も含む) まで空白で埋める。TUI の `No usage quota reported` とテーブルの `—` は変えない。
- TUI の更新で行数が減った場合は、リストと `from X/Y` の表示に使うスクロール位置を現在の行数に収める。
- `--sort` を省いた `--tui` (`--input` 付きも) は、statusline の呼び出しと同じ `weekly-reset` (長期枠の期限が近い順) で並べる。table / JSON / statusline の既定は `provider` のまま変えない (table / JSON は外部のツールが行の順に依存しうる)。明示した `--sort` はどのモードでも優先し、TUI の `provider` は取得順にする。既定は `Cli::sort_key` の1か所で解決し、`--sort` に clap の固定の既定値を付けない。付けると省略を見分けられず、TUI の既定が効かなくなる。
- TUI の一覧のタイトルに、今の並び順を `--sort` の値の名前で出す (` Accounts · from 1/5 · sort: weekly-reset `)。名前は `SortKey::as_arg` から取り、clap の値の名前と一致することをテストで確かめる。
- TUI の自動更新で並びが変わったとき (長期枠がリセットされた行が後ろへ動くなど) は、途中までスクロールしていれば、一覧の先頭に出していたアカウントを新しい並びでも先頭に保つ (`App::replace_report`)。先頭 (位置0) にいるときは先頭のまま、期限が最も近い行を見せる。アカウントは provider・profile・profile_email・label・group_label で照合する (Chrome の表示名は重なりうる)。見つからなければ位置を新しい行数に収める。
- TUI のアカウントは行に展開して描画し、表示領域より高いアカウントも見える部分を残す。スクロールと `from X/Y` はアカウント単位を維持する。
- TUI の残り1〜59秒は `1m` と表示し、期限前の利用枠を `0m` にしない。
- Keychain や Cookie DB の読み込み失敗は `cache::CredentialError` として返し、共有キャッシュへ保存しない。直後の再実行でも鍵の取得と縮退判定をやり直す。
- TUI の初期取得・自動更新中の警告は `diagnostics::Diagnostics` で集め、ヘッダーに表示する。描画中に stderr へ直接書き込まない。通常のコマンドでは従来どおり stderr に出す。
- テーブルにも `--no-color` / `NO_COLOR` / `TERM=dumb` を適用する。端末幅の自動調整は保つ。
- キャッシュ描画でも `--only` を適用してから statusline の非表示設定を処理する。
- `[providers].exclude` は table / JSON / statusline / TUI とキャッシュ描画に適用する。除外対象は取得せず、`--only` で明示したプロバイダは設定より優先する。旧 `[statusline].hide` は statusline 限定のまま保つ。
- `--init-config --config <PATH>` は指定先へ排他的に新規作成し、既存ファイルやリンクを上書きしない。情報表示モードでは設定を読み込まない。
- 同じ Chrome ディレクトリの同じプロバイダを二重取得しない。別プロバイダの設定とラベルは保持する。表示名が衝突する雛形は一意なディレクトリ名を使い、照合ではディレクトリ名を優先する。
- 同じディレクトリのプロバイダ別の設定行は、`--profile` / `--only` を付けても各プロバイダをその行のラベルで表示する。行の受け持ちは config の `providers` だけで決め、`--only` はその後で当てる (`--only` は `providers` より優先し、どの行も挙げないプロバイダはそのディレクトリの先頭行で表示する)。
- Antigravity の `ps` / `lsof` は非同期で待ち、各1秒の期限とキャンセル時の終了を設定する。探索を含むローカル経路全体の5秒制限も維持する。
- Grok の認証情報は小数秒を捨てず作成時刻を比較する。
- Grok の `/v1/user` が `subscriptionTier: null` を返し (Free と確定)、credits の応答に `creditUsagePercent` が無いときは、長期枠を作らない (`--json` の `weekly` は `null`)。Free に効くのはモデル別の24時間のローリング枠で、credits の期間の終わりに回復するとは確かめられていない。期間だけの枠を作ると、バーは常に空で0%に見える。期間の終わりも待てば戻るリセットに見え、`--sort weekly-reset` ではリセットが近い行として上に来る。`creditUsagePercent` が明示されていれば、`0` でも枠を作る。有料のプランと、`subscriptionTier` の項目が無い応答では、使用率を `None` にした枠を期間とリセット時刻ごと残す。
- Grok の拒否の記録 (`limit_observation`) は、現在の状態ではなく過去の出来事として出す。拒否でサーバーが返す `actual` はライブの値ではない。21時間あいた拒否のあいだに成功した要求が3件あっても、615636のまま変わらなかった。手元の要求ごとのトークン数の記録とも合わない。今の使用量と回復の時刻は、モデルへの要求を送らなければ分からない。要求は利用枠を消費するため、ai-usage は送らない。記録を `used_percent`・`resets_at`・推定の回復時刻に変換しない。拒否から24時間を過ぎて記録を出さなくなっても、そのモデルが使えるようになったとは扱わない。
- 拒否の記録は `usage unknown` と並べて出す。TUI は2行で、`24h  usage unknown · grok-4.7 (rolling)` の次の行に `refused 2h ago (11/06 金 08:08) · server reported 615636/600000 tokens` を出す。日時はリセット日時と同じ形 (`MM/DD 曜 HH:MM`、ローカル時刻) にする。statusline は `24h grok-4.7 refused 2h ago` を、枠の無い行では `usage unknown` の直後に、枠のある行では枠の欄の後ろに足す。テーブルは短期枠の欄に `24h grok-4.7 · usage unknown · refused 2h ago` を出し、短期枠がある行では枠を隠さず同じ欄の2行目に足す。
- 拒否の記録の色は、使用率の `Level::Caution` と同じ黄 (`render/palette.rs` の `REFUSAL`、256色の178) にする。TUI で黄にするのは `refused … ago (日時)` だけで、`usage unknown` とトークン数は `MUTED`、`24h` とモデル名は `LABEL` にする。statusline は記録の全体を黄にする。テーブルは comfy-table の名前付きの黄 (テーブルの使用率60〜85%と同じ `Color::Yellow`) で記録のセルを塗る。短期枠と記録が同じセルに並ぶときは、セルに色を付けない。comfy-table はセルに1色しか付けられず、付けると記録が短期枠の段階色 (90%なら赤) になるため。`ALERT` の赤は取得の失敗と残り7日未満の手動リセットの期限に残し、拒否の記録には使わない。赤は、ローリング枠がもう空いているかもしれないのに「いま止められている」と読める。
- stdout へは `render::write_stdout` で書き、`print!` / `println!` を使わない。読み手が先に閉じた pipe (`| head`) は panic させず、`run_cli` で終了コード 0 の正常終了にする。
- `--reset-at` のときは、長期枠の日時を出せない行 (時刻不明・リセット済み・長期枠なし・短期枠のみ) にも同じ17桁を空け、後ろに続く `↻` の列を揃える。
- TUI と statusline の利用枠のリセット日時は、括弧も含めて直前の残り時間と同じ色にする。同じ残り秒数と周期のしきい値から求めた `Paint` / `Style` を再利用し、日時だけ別に色を判定しない。
- TUI と statusline に共通する要素の色は、`render/palette.rs` の同じ関数で決める。各レンダラーは `Paint` の変換 (statusline は ANSI SGR、TUI は ratatui の `Style`) だけを持ち、色番号を描画側に直接書かない。
- statusline の出力はバイト単位で保つ。区間の区切りと末尾の `\x1b[0m` を変えず、同じ色の区間も結合しない。
- TUI では親の `Line` / `Paragraph` に太字や色を置かず、Span ごとに付ける。親に置いた装飾は、色を付けない Span にも引き継がれる。`--no-color` / `NO_COLOR` / `TERM=dumb` では色も太字も付けない。
- 手動リセットの表示 (statusline・TUI・テーブル) は、通常の週間枠を回復するリセット (`full` と `weekly`) だけを数え、2つを1つの回数にまとめる。`fable`・`five_hour`・`other` は表示せず、`--json` にだけ残す。残りが0回なら表示しない。1回も残っていない行には statusline の `↻` も TUI の `↻` 行も出さず、テーブルのセルは `—` にする。テーブルの **Weekly resets** 列は、出すものがある行が1つも無ければ省く。この規則は `render/manual_resets.rs` の `summarize` の1か所に置き、取得できなかった回数 (`?`) は0回と区別して出す。回数が分かっている付与と分からない付与が1つの回数にまとまるときは、分かっている分だけを合計にせず `?` にする (テーブルと TUI は、そのとき期限の内訳を出さない)。
- Claude の取得側で、付与が無いときに0回を補うのは `full` だけにする (`--json` に確定の0回を残すため)。`5h` は、5時間枠だけを回復する付与が届いたときだけ入れる。
- Claude の付与のうち `gives_back_weekly` が `true` のものは、`clears` に関係なく `fable` にする。claude.ai の設定画面も、この印を先に見て Fable のリセットとしてまとめる。新モデルの公開時に配られるこの付与は、`clears` に使用中の枠しか挙げない。5時間枠を使っているアカウントでは `five_hour` と `seven_day_overage_included`、使っていないアカウントでは後者だけになる。`clears` で分けると、同じ付与が一方では `5h`、もう一方では `other` になる。`type` (この付与では `full`) は分類に使わない。`fable` は週間枠そのものを回復しないので、表示では数えない (`--json` には残す)。
- `seven_day_overage_included` は、`1w` として描く `seven_day` とは別の枠として扱う。同じ応答で `seven_day` が57%、`seven_day_overage_included` が0%だったため、`gives_back_weekly` の無い付与でも週間枠に数えない。
- 手動リセットを表示で数えるかどうかは `ResetKind::restores_weekly_window` で決める。crate 内の網羅 match (`Full | Weekly` だけが true) にして、種類を足したら数えるかどうかをコンパイラが問うようにする。`full` と `weekly` を分けて出さないのは、Claude の付与が `clears` (と `type`) に今使っている枠しか挙げないため。同じ「One full limit reset」の付与が、5時間枠を使っているアカウントでは `full`、使っていないアカウントでは `weekly` になる (2026-11-11 に実応答で確認。claude.ai の設定画面も `clears` で分けるので、公式の分類も揺れる)。並びは、利用できる付与、一時停止中の付与の順の2グループだけにする。`ResetKind::rank` (claude.ai の設定画面の並び) はライブラリの公開 API として残すが、表示には使わない。消すのは、リリースで互換性を崩すと決めたときにする。`ResetKind` は提供元が種類を増やすたびに広がるので `#[non_exhaustive]` とし、未知の値は JSON でも `other` として読む (表示はしない)。
- TUI と statusline の利用枠のリセット日時は、`render/reset.rs` の同じ関数で日本語の曜日を付ける。TUI は別年の日時に年も残す。手動リセットはどのレンダラーでも種類名を出さず (テーブルも `2 (1@10/23 05:27, 1@10/30 03:57)`)、statusline と TUI は共通パレットのティールの `↻` を使う。`paused` は省かず、TUI は付与ごとの期限を下の行に残し、`1@12/01 火 04:49` のように括弧なしの曜日を付ける。
- 手動リセットの期限の日時は、statusline と TUI のどちらも残り7日未満だけ赤にし、ちょうど7日は通常色のままにする。TUI は期限をすべて並べるため、日時ごとに判定する。
- TUI は現在時刻を1回の描画につき1度だけ取り、並べ替え (既定の `weekly-reset`) と全アカウントの残り時間・期限の色に同じ時刻を使う。行ごとに取り直すと、期限の境界で行によって判定が食い違う。
- TUI のディスク欄は、描画と切り離した `std::thread` の切り離しスレッドで読む。パージ可能な量の問い合わせは1回40〜120msかかり、戻らないこともある。`tokio::task::spawn_blocking` は終了時に作業の完了を待つため使わない。2秒を過ぎた取得は `no response` の表示に切り替えるだけで打ち切らず、同じボリュームの次の取得は前回が戻ってから30秒後に始める。
- 追加ボリューム (`[tui] disk_mounts`) は、`getfsstat(MNT_NOWAIT)` のマウント表でマウントポイントかつローカルだと確かめてから問い合わせる。ネットワークボリュームには問い合わせない。抜いたディスクやネットワークボリュームは古い値を出さず `unavailable` にする。
- ディスクの使用率は Finder と同じく `total − 重要な用途に使える容量` で数え、表示する%と使用中の部分の色に同じ値を使う。重要な用途の容量が0・欠落・総容量超えのときは通常の空きで代え、パージ可能な量は不明として扱う (0にしない)。
- ディスク欄で段階色を付けるのは、バーの使用中の部分と % だけにする (しきい値の 80/90/95% は変えない)。パージ可能の部分は灰色、空きの部分は暗い灰色にする。
- ディスク欄はアカウント一覧に6行を残せる高さのときだけ枠付きで出し、足りなければ枠なしの1行、それも足りなければ出さない。
- ディスク欄の行どうしでバーの幅を揃える (説明の最も長い行に合わせる)。説明はバーを16セル残せる範囲で最も詳しいものを選び、狭い端末でだけバーを6セルまで縮める。バーの3区分の合計は常にバーの幅に一致させ、最低1セルの補正は使用中と空きにだけ掛ける。1セルに満たないパージ可能分のために使用中のセルを削らない。
- ディスクの行のバー・使用率・内訳・状態の文言と色は、`render/disk.rs` の区間で決める。TUI と `--disk` は、その区間を自分の形式に変換するだけにする。
- `--disk` は `run` の先頭で、設定の読み込みより前に分岐する。Chrome・Keychain・ネットワーク・共有キャッシュには触れず、`--mount` を付けたときは設定ファイルも読まない。
- `--disk` と併用を拒否するのは `--tui` / `--statusline` / `--input` / `--list-profiles` / `--init-config` だけにする。使用量向けの指定 (`--profile` / `--only` / `--sort` / `--cache-ttl` / `--refresh` など) と `--no-disk` / `[tui].disk` は無視し、エラーにしない。ほかのツールが、利用者の設定したコマンド列に `--disk` を足して呼ぶため。
- `--disk` は各ボリュームを切り離しスレッドで1回ずつ読み、全ボリュームで1つの期限 (`disk::OVERDUE`、2秒) まで待つ。期限までに戻らないボリュームは `timeout` (人向けの表示は `no response`) とし、そのスレッドは join しない。全部そろえば期限を待たずに出力する。
- `--disk --json` は、どの状態でも全キーを出す (不明は `null`)。値はバイトのまま出し、`used_percent` も丸めない。キーを消したり意味を変えたりするときは `schema_version` を上げる。個々のボリュームの失敗は `status` で表し、終了コードは0のままにする。

再現条件と修正根拠は [保守レビュー記録](docs/maintenance.ja.md) を参照。

`tests/shared_cache.rs` は OAuth 更新の401と503の両方で、同時起動した CLI と後続の
table / statusline が1回の更新要求を共有することを確認する。503も送信済みの
refresh token を外側の再試行で再送しないことが重要。

## Dependency safety

`wreq` 5.x and `wreq-util` 2.x were yanked in 2026-08 when upstream reset its
version numbering (`wreq` 5.3.0 → 0.15.3, `wreq-util` 2.2.6 → 0.1.0; the
`6.0.0-rc.*` / `3.0.0-rc.*` lines are frozen — see
<https://github.com/0x676e67/wreq/issues/1254>). This project tracks the current
`wreq` 0.16.x + `wreq-util` 0.2.x line. Upstream ships breaking changes as new
minor versions (0.16 → 0.17), so bump both crates together and re-check the API
surface used in `http.rs` / `antigravity.rs` (`emulation`,
`tls_cert_verification`, `tls_verify_hostname`, `RequestBuilder::form`).

`wreq` 0.16 depends on `lru` 0.18.2 or later (0.19.x since 0.16.5), which fixes
RUSTSEC-2026-0002 (`iter_mut`) and RUSTSEC-2026-0253 (`pop`). The former
`pool_max_idle_per_host(0)` workaround that disabled connection pooling was
therefore removed; run `cargo audit` after every dependency update.

Feature flags on `wreq` 0.16: `form` is required for `RequestBuilder::form`
(used by `post_form`), `system-proxy` keeps the macOS system-proxy detection
that 5.x enabled by default (`macos-system-configuration`), and `charset` stays
off because every endpoint returns UTF-8 JSON (`Response::text` then decodes as
UTF-8 only). The browser client uses `Emulation::Chrome149` so the TLS/HTTP2
fingerprint and `sec-ch-ua` brand version match the pinned `UA` constant.
`ClientBuilder::emulation` overwrites the TLS / HTTP1 / HTTP2 / default-header
sets in one call, so it must come **before** `user_agent` — the current order is
correct and swapping it would silently drop the pinned `UA`.

`system-proxy` pulls `system-configuration`, and that crate's version matters:
0.6.x panics (`Attempted to create a NULL object`, `dynamic_store.rs`) when
`SCDynamicStoreCreateWithOptions` returns NULL because `configd` is unreachable,
which crashes the whole binary in sandboxed environments. 0.7.0 returns `None`
instead, and `wreq` 0.16 handles that. The 0.16 line therefore also fixed a
reachable panic — confirm `system-configuration` stays at ≥ 0.7 after dependency
bumps (`cargo tree -p wreq -i system-configuration`).

Note that `wreq` enables the system proxy by default (`auto_sys_proxy = true`)
and applies **no loopback exclusion**, so any client that must not leave the
machine has to call `no_proxy()` explicitly — see the Antigravity localhost
client below.

The TUI disk panel adds `objc2-foundation`, `objc2`, and `libc` as macOS-only
dependencies (`[target.'cfg(target_os = "macos")'.dependencies]`), so the crate still
builds elsewhere and the panel just reports `unavailable`. `objc2-foundation` runs with
`default-features = false` and only the classes it needs; its NSURL query is a safe
fn, unlike the CFURL bindings in `objc2-core-foundation`. All `unsafe` code in the crate
lives in `src/disk/macos.rs`: two `getfsstat` calls into a `libc::statfs::default()`
buffer and the read of Foundation's NSURL key constants. Keep it there.

## Adding a provider

Add a `Provider` variant in `model.rs`, a `fetch()` module returning `Usage`,
and a matching `FetchSpec` variant in `lib.rs`, plus provider-specific render
metadata. Every returned `Window` must carry its real `WindowKind`; renderers
must not infer a period from the provider.

## Usage windows

- **Codex** — `window_kind` in `codex.rs` derives the kind from
  `limit_window_seconds`: up to 8 hours is `FiveHour`, up to 2 days `Daily`, up to
  14 days `Weekly`, and anything longer `Monthly`. `FiveHour` fills the short slot,
  everything else the long one. Never label by position: ChatGPT Free and Go return
  their only window as `primary_window` with `2592000` seconds (30 days) and
  `secondary_window: null`. The position is used only when the length is missing.
  Codex's cache keys start with `codex-v2-` because older versions saved the 30-day
  window as weekly, and a cached row does not keep the length needed to correct it.
- **Claude Fable** — `parse_fable_window` in `claude.rs` reads the `limits[]` entry
  with `kind: "weekly_scoped"`, `scope.model.display_name` `Fable`, and a null or
  absent `scope.surface`; `percent` is the share of the Fable window itself.
  Responses without that entry fall back to `seven_day_overage_included`. The
  window is `Usage.fable`, not `long`: it must not replace the `1w` window. The CLI
  report carries it as `CliAccount.fable`, while the library's `Report` leaves it
  out. The table and the TUI show it whenever Claude reports it; the statusline
  needs `--statusline-fable`. Claude's cache keys start with `claude-v2-` so results
  saved before the window existed are not reused.

## Manual resets

Claude and Codex rows carry `Usage.manual_resets: Option<Vec<ManualReset>>`.
`None` means the provider has no such data (every other provider); a
`ManualReset` with `remaining: None` means the count could not be fetched. Never
fold an unknown count into `0` — `0` is a confirmed "no resets left".

- **Claude** — the usage request adds `?cedar_ember=1` (the opt-in the settings
  page uses) and reads `cedar_ember = { eligible, grants: [{ id, resets_left,
  clears, gives_back_weekly, ends_at, paused }] }`. A grant with
  `gives_back_weekly: true` is `fable` whatever it `clears`: the settings page
  checks that flag first and groups grants as full / fable / session / other,
  and describes the Fable reset as resetting the Fable limit and leaving this
  week's Fable usage out of the weekly limit.
  Those model-launch grants (first seen 2026-11-09) carry `type: "full"` and list
  only the windows in use — `five_hour` + `seven_day_overage_included`, or just the
  latter on an account whose five-hour window is idle — so classifying them by
  `clears` made one grant read `5h` on one account and `other` on another.
  Otherwise `clears` decides the kind: `five_hour` + `seven_day` → `full`, one of
  them → `5h` / `1w`, anything else → `other`. `type` is ignored, and
  `seven_day_overage_included` never counts as the weekly window: it is not the
  `seven_day` window drawn as `1w` (the same response reported 57% and 0%).
  Expired grants (`ends_at <= now`), spent grants (`resets_left == 0`), and
  duplicate ids are skipped; paused grants stay with `paused = true`. A zero
  entry is added only for `full` when no grant of that kind exists, so
  `--json` still reports a confirmed `0` (`eligible: false` yields `full 0`).
  `5h` gets no zero entry and is listed only for a live grant that clears the
  five-hour window alone. A missing payload, or a grant that is still live but
  lacks `id` / `resets_left` / `clears`, makes the whole list unknown
  (`full ?`). Regular grants follow the windows in use too: on 2026-11-11 the
  same "One full limit reset" grant came back as `type: "full"` with
  `five_hour` + `seven_day` on an account using its five-hour window, and as
  `type: "weekly"` with `seven_day` alone on an account whose five-hour window
  was idle, so it parses as `full` on one account and `1w` on the other. The
  parser keeps that distinction for `--json`; the renderers count `full` and
  `weekly` as one number and do not display `fable` / `5h` / `other` (see
  **Rendering**).
- **Codex** — `GET chatgpt.com/backend-api/wham/rate-limit-reset-credits` runs
  concurrently with `wham/usage` under a 5-second timeout, and its failure never
  fails the row. From `{ available_count, credits: [{ id, status, reset_type,
  expires_at, is_supported_by_plan }] }`, only `status == "available"` credits
  count, one reset each (`codex_rate_limits` → `full`, other types → `other`);
  plan-unsupported and expired credits are excluded. The result is unknown when
  any credit lacks `status` or a usable one lacks `reset_type`, when fewer
  credits are listed than `available_count`, or when more usable ones remain
  than it allows.
- **Rendering** (`render/manual_resets.rs`) counts only the resets that restore
  the regular weekly window. `ResetKind::restores_weekly_window` is an in-crate
  exhaustive match (`Full | Weekly`), so adding a kind forces a decision on
  whether it counts. `ResetKind::rank` (the claude.ai settings-page order) stays
  as library API, but no renderer uses it. `full` and `weekly` add into one number with no kind label
  in any renderer, and `fable` / `5h` / `other` are not displayed: `--json`
  keeps them, so a missing `↻` does not mean there is no such grant. Expiry is
  re-checked against `now` on every draw, so an old cache never shows expired
  grants. `summarize` drops a confirmed `0` for all renderers: a row with
  nothing left gets no statusline `↻`, no TUI `↻` line, and `—` in the table,
  whose **Weekly resets** column appears only when some row has something to
  show. Unknown counts still read `?`, and a known count added to an unknown
  one reads `?` rather than the known part alone. There are only two groups, available
  grants and then paused ones (`↻ 1; paused 1`); the enum stays
  `#[non_exhaustive]` for library users. The table lists every
  expiry (`2 (1@10/23 05:27, 1@10/30 03:57)`); the statusline appends only
  the counts and the nearest known expiry (available grants first, paused ones
  only when none are available) and paints the date red under seven days. The
  TUI, which lists every expiry, does the same for each date; both renderers
  take that color from `render/palette.rs`.

## PixelLab

Implemented in `src/pixellab.rs` — auto-discovered when the Chrome profile has a
`supabase-auth-token` Cookie on `www.pixellab.ai`. Uses the browser-emulating
`wreq` client (both the Supabase auth endpoint and the PixelLab API sit behind
Cloudflare, and reject plain HTTP clients).

Auth flow:

1. Read the `supabase-auth-token` Cookie (`.0/.1/...` chunks are joined if
   split). It is URL-encoded and decodes to either:
   - the **legacy** Auth Helpers JSON array
     `[access_token, refresh_token, provider_token, provider_refresh_token, ...]`,
     or
   - the **new** `base64-<unpadded_base64url_of_json>` form containing
     `{access_token, refresh_token, expires_at, ...}`.
2. If the JWT's `exp` is within 60 s (or missing), refresh via
   `POST https://supabase.pixellab.ai/auth/v1/token?grant_type=refresh_token`
   with the PixelLab public **anon key** in both the `apikey` and `Authorization`
   headers (Supabase requires both). The anon key is a JWT baked into the JS
   bundle (`NEXT_PUBLIC_SUPABASE_ANON_KEY`), so it lives as a constant in
   `pixellab.rs`.
3. Call `GET https://api.pixellab.ai/get-account-data` for
   `{ imageAmount, imageGenerated, credits, tier }`; retry once via refresh on
   401/403/`Invalid token`.
4. Call `GET https://api.pixellab.ai/get-subscription` (best-effort; free users
   get an empty body) for `{ name, generation_reset_date, next_bill_date }`.

Map to `Usage`:

- `long` = monthly generation window (`WindowKind::Monthly`):
  `used_percent = imageGenerated / imageAmount * 100` (clamped to `[0, 100]`),
  `resets_at = generation_reset_date` (falls back to `next_bill_date`, then
  `expiry_date`). The long-window column accepts typed weekly/monthly windows;
  the per-row badge comes from `WindowKind` and therefore reads `1m`. Because
  `short == None`, the short slot is dropped and the long slot expands
  into a merged bar (`render/statusline.rs` uses `wide_gauge = 2 * gauge + 19`
  so the right edge still aligns with dual-slot rows; `render/table.rs` swaps
  in `WIDE_BAR_WIDTH = 24` for the same effect). This branch is data-driven
  ("only one quota window → merged"), so Antigravity local-server groups and
  the daily-only OAuth fallback benefit automatically.
- `short` = `None` (PixelLab has no rolling short-window quota).
- `plan` = subscription `name` (e.g. `Tier 1: Pixel Apprentice`) with
  `+ $X.XX credits` appended when the pay-as-you-go USD balance is > 0. Free
  accounts get `Tier <N>` / `Free`.
- `email` = the `email` claim in the JWT payload.

## Antigravity

Implemented in `src/antigravity.rs` — auto-discovered when a `~/.gemini` token or
a running `agy` is found; configurable via the top-level `[antigravity]` table.
`--only antigravity` skips that discovery, so it works while `agy` is not running.
Discovery does not run `agy login --status`, which would add over a second to every
uncached run. Each model group is one row (`UsageRow { group_label, usage }`), shown as
`Antigravity · Gemini` / `Antigravity · Claude&GPT`.

Antigravity (Google's agentic IDE + the `agy` CLI) reports per-model-group quota
— the "Gemini Models" and "Claude and GPT models" weekly / 5-hour windows shown
by `agy`'s `/usage`. Unlike Claude/Codex this is **not** behind a browser cookie:
Antigravity authenticates with a Google OAuth token, not a web session, so it
needs an auth path separate from `cookies.rs`.

**Follow [CodexBar](https://github.com/steipete/CodexBar)'s Antigravity
provider** — the most complete reverse-engineering of these sources:
<https://github.com/steipete/CodexBar/blob/main/docs/antigravity.md>.

Quota sources, tried in this order (1 and 3 follow CodexBar; for 2 see
[ADR 0002](docs/adr/0002-antigravity-usage-command.md)):

1. **Local `language_server`** (Antigravity app / IDE, and `agy` up to 1.5.31) — a
   localhost HTTPS server. `POST https://127.0.0.1:<port>/exa.language_server_pb.LanguageServerService/RetrieveUserQuotaSummary`
   returns the richest payload (both groups, weekly + 5-hour). Find `<port>` with
   `lsof` on the running process; `agy` up to 1.5.31 needs no CSRF token (app/IDE
   paths read `--csrf_token` from process args). Only works while the app / `agy`
   is running. From 1.5.32 `agy` listens on plain HTTP only and answers
   `401 unauthenticated: missing CSRF token`, so this source fails and the next one runs.
2. **`agy usage --json`** (`agy` 1.5.28 or later) — the public command, which returns the
   same groups in snake_case under `/command/data` (`name`, `buckets[].id`,
   `remaining_fraction`, `reset_time`). `agy_candidates` lists `agy` in the absolute
   directories on `PATH`, then `~/.local/bin`, and `cli_fetch` uses the first one whose
   `--version` succeeds and reports 1.5.28 or later. That release added `login --status`
   and stopped reporting an unknown remainder as `0`; an older `agy` may take `usage` as a
   prompt and spend quota. The check also skips the IDE's launcher, which can be on `PATH`
   under the same name. `cli_usage` then runs `agy login --status`, because a usage display
   must not start a sign-in. When either command fails, the error quotes the `Error:` line
   that `agy` wrote to stderr (up to 160 characters), which already says how to sign in; do
   not guess the cause from the exit status. `agy` runs in `/` with no stdin. Do not look
   for `agy`'s CSRF token or read its credentials from the Keychain. A configured
   `token_path` turns this source off, because `agy` may be signed in to a different account.
3. **OAuth remote** — `POST https://cloudcode-pa.googleapis.com/v1internal:retrieveUserQuota`
   with `Authorization: Bearer <token>`, returning Gemini per-model **daily**
   buckets (`{buckets:[{modelId, remainingFraction, resetTime}]}`; body `{}`).
   Note `retrieveUserQuotaSummary` returns **403** over OAuth, so this fallback has
   no groups and collapses to a single
   representative Gemini row. The token is under `~/.gemini/` (`agy`'s file-based token
   store / `oauth_creds.json`). `agy` normally keeps its token in the Keychain and writes
   that file only when the Keychain is unavailable, for example over SSH.
   When this source fails too, the row reports why `agy` failed, if a supported `agy` was
   found. In that case `cli_or_oauth` retries temporary OAuth errors itself, because the
   retry in `lib.rs` would start over and run `agy` again.
   Refresh via `oauth2.googleapis.com/token` using
   Antigravity's **own** OAuth client (its `gemini-cli` client is rejected with
   `unauthorized_client`). Discover the client id/secret from `Antigravity.app`,
   or override with `ANTIGRAVITY_OAUTH_CLIENT_ID` / `ANTIGRAVITY_OAUTH_CLIENT_SECRET`.
   Needs no running process.

The localhost client is built separately from `http.rs`'s pair because it must
disable TLS certificate **and** hostname verification for the self-signed
`language_server`. Three properties are load-bearing and must survive edits:

- `no_proxy()` — `wreq` applies the system/env proxy to `127.0.0.1` as well, and
  with verification disabled a proxy could terminate TLS and read the
  `X-Codeium-Csrf-Token`.
- `timeout` / `connect_timeout` — `wreq`'s defaults are "no timeout", and its
  only built-in fallback (`tcp_user_timeout`) is Linux-only.
- An overall cap on the whole local path (`LOCAL_FETCH_TIMEOUT`), because
  `local_endpoints()` returns the product of processes × listening ports and
  issues two requests per endpoint. Without the cap, one hung language_server
  consumes `lib.rs`'s `JOB_DEADLINE` and the OAuth fallback never runs — the
  row fails even with a valid token. The `agy` commands take 6 to 10 seconds and get
  whatever time the local path leaves, minus `OAUTH_RESERVE`. `FETCH_TIMEOUT` ends the
  fetch just before `JOB_DEADLINE`, which would replace the reason from `agy` with a
  generic timeout. `local_timeouts_leave_budget_for_the_oauth_fallback` checks this split.

Map to `Window`: `groups[].buckets[].remaining.remainingFraction` or flat
`remainingFraction` → `used_percent = (1 - remainingFraction) * 100`; bucket
reset metadata / `resetTime` (ISO-8601, epoch-seconds fallback) → `resets_at`.
Buckets without a numeric `remainingFraction` are skipped instead of being
rendered as fabricated `0%` usage; a response with no usable quota is an error.
Local summary buckets get `WindowKind::Weekly` / `WindowKind::FiveHour`; the
OAuth fallback's per-model bucket gets `WindowKind::Daily`, so its badge is
`1d` rather than being mislabeled as `5h`.
Use the most constrained (lowest-remaining) bucket per group or OAuth fallback
row for the bar. Handle both the `groups[]` summary shape and the `buckets[]` /
`quotaInfo` model shape defensively — `v1internal` is an undocumented contract
and shifts between Antigravity releases.

As of 2026-07 the local `language_server` `RetrieveUserQuotaSummary` response
returns **only `window: "weekly"` buckets** per group (its own description
line says *"Within each group, models share a weekly limit"*); `agy usage --json`
did the same in 2026-12. So both
groups' `short` slots are `None` and the render layer collapses them
into the same merged wide bar as PixelLab. Keep the `is_weekly` /
`short` split code — if Antigravity restores 5-hour buckets in a future
release, `parse_summary` will populate `short` again and rows revert to
the dual-slot layout automatically.

## Grok

Implemented in `src/grok.rs` — auto-discovered when `~/.grok/auth.json` exists
(written by `grok login`); configurable via the top-level `[grok]` table.
Chrome-independent single OAuth account, presented as one row labeled `Grok`.

Auth flow:

1. Read `~/.grok/auth.json`. The top-level key is a dynamic
   `"<oidc_issuer>::<oidc_client_id>"` string; the entry value carries
   `key` (access-token JWT), `refresh_token`, `expires_at`, `oidc_issuer`,
   `oidc_client_id`, `email`. If several entries are present the newest complete
   entry by `create_time` wins; incomplete entries are skipped. A flat document
   (no wrapper key) is also accepted.
2. Refresh via `POST <oidc_issuer>/oauth2/token` with
   `grant_type=refresh_token`, `refresh_token=…`, `client_id=…` when
   `expires_at` is within 60 s. `grok` CLI is a public OAuth client so
   `client_secret` is not needed. A refresh-token 401 surfaces a
   "Re-run `grok login`" message.
3. `GET https://cli-chat-proxy.grok.com/v1/user?include=subscription` for
   `{ email, subscriptionTier, hasGrokCodeAccess, teamId, … }`. 401/403
   triggers one refresh + retry.
4. `GET https://cli-chat-proxy.grok.com/v1/billing?format=credits` with the
   OAuth bearer and `x-xai-token-auth: xai-grok-cli`. The relevant shape is
   `{ config: { creditUsagePercent?, currentPeriod: { type, start, end } } }`.
   Non-auth failures leave `long = None`. Uses the plain `api` HTTP client.

Map to `Usage`:

- `long` = the actual `currentPeriod.type` (`Weekly` or `Monthly`), with
  `resets_at` from `currentPeriod.end`. Only an explicit `creditUsagePercent`
  (`0` included) is a measured usage rate. Never substitute
  `onDemandUsed / onDemandCap` or legacy `used / monthlyLimit`: those are
  billing amounts, not the rate limit. `short == None`, so the render layer
  uses the wide long-only slot. Without `creditUsagePercent`:
  - Free confirmed (`/v1/user` returns `subscriptionTier: null`) → no `long`
    at all, so `--json` has `"weekly": null` for the row. A period-only
    window draws as an always-empty bar that reads as 0% used, its end reads
    as a reset that restores the free limit (unverified, see below), and
    `--sort weekly-reset` ranks Grok as if it reset soon.
  - Paid tier, or no `subscriptionTier` field in the response → keep the
    window with `used_percent = None` (period and `resets_at` kept); the
    renderers write `usage unknown`.
- `short` = `None` (grok CLI does not expose a rolling short-window quota
  over REST; the 5-hour / weekly buckets that surface in the WS
  `authenticate` response are not attempted here).
- `plan` = `subscriptionTier` (e.g. `SuperGrok`); `null` / missing → `Free`.
- `email` = `email` from `/v1/user`.

The endpoints were confirmed against `grok --debug --debug-file=…` traces
(gateway `authenticate` / `session/prompt` are WS-only; the REST surface is
`/v1/{user,billing,models,responses}`). If Grok ships a public REST for the
grouped 5-hour quota, extend `fetch` to populate `short` — the render layer
will revert to the dual-slot layout automatically (see the same fallback in
`src/antigravity.rs`).

A free account can hit a model-specific rolling 24-hour token limit while the
credits billing response supplies only a weekly period and no percentage.
Neither that period nor the zero on-demand billing amounts prove 0% usage, and
no REST endpoint reports the live state of that limit. The only local trace is
the latest `shell.turn.inference_failed` event in `~/.grok/logs/unified.jsonl`
that carries `subscription:free-usage-exhausted` and the refused request's
`tokens (actual/limit)`, e.g. `615636/600000`. While that event is at most 24
hours old it becomes `limit_observation { model, observed_at, used_tokens,
limit_tokens }` (the JSON shape is unchanged). It records a past refusal and
is not a counter: the server reported exactly `615636` in refusals 21 hours
apart, with three successful requests in between, and the local per-request
token logs do not add up to the server's count either. Current usage and the
recovery time could only be learned by sending a model request, which spends
quota, so ai-usage never sends one. Never treat the historical ratio as the
live balance, the weekly percentage, or a recovery time: it must not become
`used_percent`, `resets_at`, or an estimated recovery. Successful inference
logs have no model name, so they cannot safely clear a model-specific
rejection. Read only the last 1 MiB of the log, and derive its path from the
chosen `auth.json`.

Render the record as history next to an explicit `usage unknown`, in the
caution yellow (`REFUSAL` in `render/palette.rs`, 256-color 178), never the
`ALERT` red: red reads as "blocked right now", while the rolling window may
have freed up earlier. `ALERT` stays for fetch failures and manual-reset
deadlines under seven days.

- TUI: two lines. `usage unknown` and the token text are muted, the model
  text uses the label color, `refused … ago (date)` is yellow, and the date
  uses the reset-time format (`MM/DD 曜 HH:MM`, local time). On a row without
  windows the record takes the place of `No usage quota reported`.

  ```text
    24h  usage unknown · grok-4.7 (rolling)
         refused 2h ago (11/06 金 08:08) · server reported 615636/600000 tokens
  ```

- statusline: the yellow `  24h grok-4.7 refused 2h ago`. A Free row without
  windows puts it right after `usage unknown` and pads the rest of both window
  slots, so it is not pushed to the far right:
  `  Grok   work       usage unknown  24h grok-4.7 refused 2h ago<padding>`.
  A row that has windows appends it after the window slots.
- table: `24h grok-4.7 · usage unknown · refused 2h ago` (comfy-table's named
  yellow) in the Short window cell when the row has no short window; otherwise
  the record goes on a second line of that cell, the window stays visible, and
  the cell is left uncolored, because comfy-table colors a whole cell and the
  record would otherwise take the window's level color (red at 90%).

Hiding the record after 24 hours does not mean the model is available again:
only the history disappears, and the usage stays unknown.

## Statusline cache

Normal fetches now share `src/cache.rs` across table / JSON / statusline / TUI.
The slot is provider + canonical source path; labels and CLI output filters do
not affect it. When rows saved by older versions would be wrong or incomplete, change
the provider's key prefix in `cache::key` (`claude-v2-`, `codex-v2-`, `antigravity-v2-`);
old and new binaries then keep separate entries. Entries store typed usage rows and credential
fingerprints, never credential values. Chrome fingerprints hash session-cookie
ciphertext (plus the Claude organization) from a read-only, WAL-aware connection.
Keychain and cookie decryption are lazy and skipped on a hit. OAuth fingerprints use
file metadata. Antigravity's also records whether `token_path` is set: the same file
can be found without it, and the cached rows may then come from an `agy` that is signed
in to a different account.
Successful results live for `--cache-ttl` seconds (default 120), provider errors for up to
15 seconds. Local credential-read failures are never cached. `--refresh` / TTL 0 still share updates completed after the request
began. Hold one stable OS lock per source, re-read after acquiring it, and never
unlink the lock file. Lock errors must not fall back to an unlocked fetch.
`AI_USAGE_CACHE_DIR` overrides the cache parent; always isolate it in tests.
The explicit `--input` modes and information modes do not use this cache.

`~/.claude/statusline.sh` drives the second-line usage display: it calls
`ai-usage --json`, caches the result at `/tmp/claude-statusline-<uid>/ai-usage.json`
(TTL ~120s, refreshed asynchronously so drawing never blocks), then renders it
with `ai-usage --statusline --input <cache>`. The cache filename tracks the
binary name.

Unlike the table (where comfy-table measures widths), the statusline builds its
columns by hand, so every field must be padded by **display width**, not
`char` count. `format!("{s:<11}")` counts `char`s and never truncates: a
full-width label takes two columns per `char`, a label of exactly the field
width leaves no separator (`development5h ███…`), and a longer one shifts the
whole row. `pad_display()` measures the whole string with `unicode-width`,
truncates only at grapheme boundaries using `unicode-segmentation`, and always
keeps at least one separator column. Per-character width sums split emoji and
overcount ZWJ sequences, flags, and ligatures. Labels come from
user-supplied config, email local-parts, and Chrome profile names, so all three
cases occur in practice.

The serialized account keys remain `five_hour` / `weekly` for external and
cache compatibility, while each non-null window now includes a `kind`
(`five_hour` / `daily` / `weekly` / `monthly`). `kind` is optional during
deserialization so caches written by older binaries still render with the
legacy slot/provider label fallback. `used_percent: null` means unavailable
usage and is distinct from a measured 0%; older numeric caches still load.
Legacy PixelLab and Grok rows also use
monthly reset-warning thresholds, matching their `1m` labels instead of the
weekly defaults. The optional `manual_resets` array (`kind`, `remaining`,
`expires_at`, `paused`) is likewise skipped when absent, so older caches render
without the `↻` suffix; unknown future reset kinds deserialize as `other`.

`--statusline --input <cache>` is a cache-only render path: it must not discover
Chrome profiles, access Keychain, or call the network. `--list-profiles` and
`--init-config` remain higher-priority information modes when combined with
cache flags.

**Gotcha after a rename or reinstall:** when the binary name (or cache key)
changes, the new cache file doesn't exist yet, so every usage row — Antigravity
included — is briefly empty until the first draw spawns the background
`ai-usage --json` that repopulates it. That's a cache-warmup delay, not a fetch
failure. Confirm with `ai-usage --only antigravity --json` before digging into a
provider: a `weekly` window means the local quota server or `agy usage --json` is
working, while the OAuth fallback gives a single Gemini row with a daily window. Some
accounts have only the Gemini group, so a missing `Claude&GPT` row is not a failure.

## Repo hygiene

The GitHub repo is public and MIT-licensed. CI (`.github/workflows/ci.yml`)
runs `make setup` + `make ci` on macOS, then builds for Apple Silicon.
The release workflow (`release.yml`) is `workflow_dispatch` — it bumps
`Cargo.toml` to a `YY.M.NNN` version (numbered in JST), tags it, builds
the Apple Silicon archive, attaches it with `SHA256SUMS-<version>.txt` to
a GitHub Release, and rewrites `Formula/ai-usage.rb` in the
`owayo/homebrew-ai-usage` tap to point at the archive (macOS only, no
bottles). The tap push uses a GitHub App token (see the comments in
`release.yml`); without the App settings `update-homebrew` warns and skips
instead of failing the release. The README's badges, installation and license blocks and the command tables
in [Development](docs/development.md) and [開発](docs/development.ja.md) are generated.
Update the source workflows, Makefile or Cargo.toml before regenerating them. Never
commit personal paths, emails, org names, or live tokens / secrets — use `~` /
`$HOME` placeholders in docs and examples.

## Library API

`src/main.rs` is a thin CLI entry point. Existing processing helpers and CLI tests
live in `src/lib.rs`; `src/embedding.rs` exposes the typed application API described
in README. Keep fetch/credential/Markdown logic shared with the CLI. Embedding must
not parse host arguments, print results, install process-global handlers, or exit.

## Architecture decisions

Record each significant design decision in a numbered file under `docs/adr/`. Include the rationale and review conditions, then add its number, linked title and status to the [index](docs/adr/README.md).
