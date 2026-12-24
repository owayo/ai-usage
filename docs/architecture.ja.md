# 動作の仕組み

```mermaid
flowchart LR
    A[Chrome プロファイル] --> B[Cookie 復号]
    C[CLI OAuth 情報] --> D[使用量 API 取得]
    B --> D
    D --> E[テーブル / JSON 描画]
```

ブラウザ認証プロファイルと CLI OAuth プロバイダについて:

1. **Cookie 復号**: `~/Library/Application Support/Google/Chrome/<profile>/Cookies` の
   Cookie を、macOS Keychain の **Chrome Safe Storage** キーで復号 (標準の `v10`
   AES‑128‑CBC 方式)。稼働中の SQLite DB は読み取り専用で開くため、未チェックポイントの
   WAL にある最新 Cookie も取得できます。`claude.ai` / `chatgpt.com` / `www.pixellab.ai` 本体に Chrome が送信する Cookie だけを
   再送し、`evilclaude.ai` のような suffix 類似ドメインは無視します。分割された session
   Cookie は suffix が数値 (`.0`, `.1`, ...) の場合だけ受け入れます。
2. **Claude** — `sessionKey` Cookie で `claude.ai/api/organizations/{org}/usage` を呼び
   `five_hour` / `seven_day` の `{utilization, resets_at}` を取得。同じ呼び出しに
   `?cedar_ember=1` を付け、手動リセットの付与分 (`cedar_ember.grants[]` の `resets_left`、
   回復する枠 `clears`、Fable の使用量を週間上限から外す印 `gives_back_weekly`、期限 `ends_at`、一時停止 `paused`)
   も読みます。Claude Fable 専用の週間枠は、`limits[]` のうち `kind` が `weekly_scoped`、
   `scope.model.display_name` が `Fable` で、`scope.surface` が `null` か無いものから読みます。
   該当する要素が無い応答では、`seven_day_overage_included` を使います。
3. **Codex** — `__Secure-next-auth.session-token` Cookie を `chatgpt.com/api/auth/session` で
   Bearer トークンに交換し、`chatgpt.com/backend-api/wham/usage` を呼んで
   `rate_limit.primary_window` / `secondary_window` を取得。枠のバッジは、並び順ではなく
   `limit_window_seconds` で決めます。8時間以下は `5h`、2日以下は `1d`、14日以下は `1w`、
   それより長ければ `1m` です。ChatGPT の Free と Go は `primary_window` に30日の枠を1つだけ
   返すため、`1m` と表示します。手動リセットの残数は
   `wham/rate-limit-reset-credits` (`available_count` と `credits[]`) から並行して取得し、
   5 秒で打ち切ります。この補助取得が失敗しても使用量の行は残り、残数は `?` になります。
4. **Antigravity** — 次の3つを順に試し、最初に取得できた結果を使います。最初の2つは、
   モデルグループごとに1行を返します。3つ目を試す時間を残すため、最初の2つは合わせて15秒で
   打ち切ります。
   1. **起動中の Antigravity.app・IDE・`agy` が localhost で動かす quota サーバー**。app/IDE は
      プロセス引数の `--csrf_token` で認証します。`agy` は 1.5.31 まで、トークン不要の
      endpoint を公開しています。それより新しい版は CSRF トークンを要求しますが、ai-usage は
      そのトークンを探しません。プロセスと待受ポートの探索は非同期に実行し、各 `ps` / `lsof`
      に1秒の期限を設けます。期限切れやキャンセル時は、探索用のプロセスも終了します。探索を
      含めて5秒で打ち切ります。
   2. **`agy usage --json`**。`PATH` か `~/.local/bin` にある `agy` 1.5.28 以降で使います。
      それより古い版と、IDE の起動コマンドのように名前が同じだけのコマンドは飛ばします。
      先に `agy login --status` を確かめるので、サインアウト中の `agy` に使用量は問い合わせません。
      認証情報は `agy` が自分で読みます。`agy` を起動しておく必要もありません。作業中の
      プロジェクトを読み込ませないよう、`/` で実行します。`[antigravity].token_path` を指定すると、
      この方法は使いません。`agy` が別のアカウントでサインインしている可能性があるためです。
   3. **Google の `cloudcode-pa.googleapis.com/v1internal:retrieveUserQuota`**。`~/.gemini` の
      OAuth トークンか、`[antigravity].token_path` のトークンを使います (必要に応じて refresh)。
      これも失敗したときは、`agy` で取得できなかった理由を行に表示します。使える `agy` が
      無ければ、OAuth のエラーを表示します。

   1つのグループに同じ周期の bucket が複数あれば、最も制約が厳しいものを表示します。OAuth の
   応答にはグループが無いので、全体で最も制約が厳しい bucket を1行で表示します。
   `remainingFraction` は nested / flat のどちらの形も読み、数値がない bucket は除外します。
   グループ別の quota は実周期に応じて `1w` / `5h`、OAuth の日次 quota は `1d` と表示します。
   トークン更新には Antigravity.app から取得する OAuth クライアント情報、または
   `ANTIGRAVITY_OAUTH_CLIENT_ID` / `ANTIGRAVITY_OAUTH_CLIENT_SECRET` の指定が必要です。
   両方とも利用できない場合、期限切れのトークンファイルだけでは取得できません。
5. **PixelLab** — `www.pixellab.ai` の `supabase-auth-token` Cookie を、従来の URL
   エンコード済み JSON 配列形式と Supabase の `base64-` + padding なし Base64URL
   オブジェクト形式の両方から読み、access/refresh token を取り出します。期限切れなら
   `supabase.pixellab.ai/auth/v1/token` で更新した上で
   `api.pixellab.ai/get-account-data` (月次生成枠 `imageGenerated / imageAmount` と
   プリペイド `credits`) と `api.pixellab.ai/get-subscription` (プラン名 +
   `generation_reset_date`) を取得。月次枠はレイアウト共通化のため長期スロットに
   表示し、行内バッジを `1w` ではなく `1m` にして週次と誤読しないようにする。5 時間枠が
   ない provider は 5h スロットを畳んで長期スロットを横長バー(通常の 2 スロット分の
   横幅)に拡張する。
6. **Grok** — `~/.grok/auth.json` (`grok login` が書き出す) の OAuth 情報を読み、
   複数の認証 entry がある場合は小数秒を含む RFC 3339 作成時刻で最新の完全な entry を選び、不完全な entry は
   無視する。期限が近ければ `auth.x.ai/oauth2/token`
   (`refresh_token` grant、public OAuth
   client なので secret 不要) で更新した上で
   `cli-chat-proxy.grok.com/v1/user?include=subscription` でプラン (`subscriptionTier`
   → null は `Free`) を、`cli-chat-proxy.grok.com/v1/billing?format=credits` で
   現在のクレジット期間を取得する。期間の種別を `1w` / `1m` のバッジに、終了日時を
   リセットまでの残り時間に使う。使用率は `creditUsagePercent` が明示された場合だけ
   表示し、明示の `0` もそのまま使う。Free のアカウント (`subscriptionTier` が `null`)
   で使用率が欠けたときは、長期枠を作らない。Free に効くのはモデル別の24時間のローリング枠で、
   クレジット期間の終わりに回復するとは確かめられていないためである。有料プラン、または
   `subscriptionTier` の無い応答で使用率が欠けたときは、期間とリセットを残し、0% を作らず
   `usage unknown` と表示する。CLI ログに直近24時間のモデル別 Free 枠の拒否があれば、
   拒否からの経過時間と日時、サーバーが返したトークン数を履歴として表示する。この数は
   ライブの値ではなく、21時間あいた拒否でも同じ値だった。今の状態を確かめるには、利用枠を
   消費するモデルへの要求が要る。そのため、拒否の記録を使用率・リセット時刻・回復の見込みに
   変換しない。推論成功ログにはモデル名がないため、別モデルの成功で拒否記録を消さない。

## Cloudflare と再試行

`claude.ai` と `chatgpt.com` はいずれも Cloudflare の背後にあるため、HTTP クライアント ([`wreq`](https://crates.io/crates/wreq)) が Chrome の TLS/HTTP2 フィンガープリントをエミュレートし、プロファイルの `cf_clearance` Cookie を再送します (素の HTTP クライアントは `403` になります)。通信エラーと HTTP `408` / `429` / `5xx` は GET / POST とも同じ再試行ポリシーで処理し、各プロバイダのジョブは再試行を含めて 20 秒以内に打ち切ります。ただしトークンの refresh を送信したあとの失敗は再試行しません。ai-usage はローテーション後の refresh token を書き戻さないため、フェッチをやり直すとサーバ側で既にローテーション済みのトークンを再送してしまうためです。

## ディスク使用量

`--tui` のディスク欄と `ai-usage --disk` は、Foundation の `NSURL` が返すボリュームのリソース値から、各ボリュームの容量をローカルで読みます。ネットワークには何も送りません。ディスク使用量は、使用量の `--json`・テーブル・`--statusline`・共有キャッシュのいずれにも含めず、`--disk` で別に出力します ([ディスク容量の出力](cli-reference.ja.md#ディスク容量の出力))。

- **全体**: ボリュームの総容量。
- **利用可能** (`available`): 重要な用途に使える容量。Finder が「利用可能」と表示する値で、パージ可能な領域を含みます。
- **空き** (`free`): 今この時点で空いている領域。
- **パージ可能** (`purgeable`): 利用可能から空きを引いた値。推定値のため、Finder が表示するパージ可能の値と一致するとは限りません。

使用済みの容量は「全体 − 利用可能」で求めます。そのため、使用率は Finder が示すディスクの埋まり具合と一致します。重要な用途に使える容量を返さないボリューム (一部の外付けディスクや Time Machine のディスクなど) は、利用可能を空きと同じ値にし、パージ可能の部分を表示しません。容量は Finder と同じ10進の単位で表示します (1 GB = 1,000,000,000 バイト)。使用率が 0% や 100% になるのは、ディスクがちょうど空か満杯のときだけです。

起動ディスク (`/` にマウントされたボリューム) は常に先頭の行で、macOS が返すボリューム名 (例: `Macintosh HD`) で表示します。`[tui].disk_mounts` のボリュームは、その後に書いた順で続きます。欄の見出しは凡例を兼ねています (`Disk · █ used ▒ purgeable ░ free`)。各行には、ボリューム名、バー、使用率に続けて、`70.8 GB available of 494.4 GB · 13.1 GB free · 57.7 GB purgeable` のような内訳を表示します。使用済みの部分と使用率の数字は、使用率に応じて利用枠のバーと同じ4色で表示します。80% 未満は緑、80% 以上は黄、90% 以上は橙、95% 以上は赤で、数字は 90% 以上で太字にもなります。パージ可能の部分は灰色、空きの部分は暗い灰色です。ボリューム名と内訳は灰色、古い値の経過時間と最初の値が届くまでの `reading…` は暗い灰色、`no response` は黄、`unavailable: …` は赤で表示します。各部分は字形で区別できるため、色がなくても読めます。`--no-color`・`NO_COLOR`・`TERM=dumb` では、TUI のほかの部分と同じく色も太字も付けません。幅の狭い端末ではバーを残し、後ろの文字列を段階的に短くします。全内訳から項目を減らしていき、利用可能の容量だけを経て、最後は使用率だけになります。

読み取りはバックグラウンドのスレッドで行うため、描画とキー操作が読み取りを待つことはありません。最初の読み取りは TUI を開いたときに始まり、各ボリュームは前回の読み取りが終わってから30秒後に読み直します。この間隔は、使用量の1分ごとの更新とは独立しています。同じボリュームの読み取りは、同時に1つしか実行しません。読み取りが2秒を超えると、その行は `no response` と表示します。前回の値があればそれを残し、経過時間 (例: `· 3m ago`) を添えます。終了時に、止まった読み取りを待つことはありません。読み取りに失敗した場合も、前回の値を経過時間付きで残します。`--tui --input` でも、アカウントの使用量は保存済みファイルから読みますが、ディスクの値は常にこの Mac から直接読みます。

`ai-usage --disk` は、同じ行をダッシュボードなしで表示します。バー・使用率・内訳・色はディスク欄と同じコードで組み立てるため、2つの表示は食い違いません。端末の幅が分からないので、バーは常に20セルにし、最も詳しい内訳を表示します。各ボリュームは別々のバックグラウンドのスレッドで1回ずつ読み、全体で最大2秒待ちます。それまでに結果が返らないボリュームは `no response` と表示し、その読み取りを待たずに終了します。読み取りの処理が想定外の誤りで異常終了した場合 (panic) は、ディスク欄と `--disk` のどちらも、戻らない読み取りではなく読み取りの失敗として表示します。

`[tui].disk_mounts` と `--mount` の各項目は、問い合わせる前にシステムのマウント表と照合し、ネットワークボリュームには問い合わせません。そのため、応答しないネットワーク共有で TUI や `--disk` が止まることはありません。マウントされていない項目やネットワークボリュームの表示は [設定](configuration.ja.md#設定オプション) を参照してください。

## プライバシー

Anthropic / OpenAI / Google / PixelLab / xAI への認証付き使用量リクエスト以外、データは外部に出ません。トークンや Cookie を出力・保存することもありません。
