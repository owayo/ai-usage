# How it works

```mermaid
flowchart LR
    A[Chrome Profiles] --> B[Decrypt Cookies]
    C[CLI OAuth Credentials] --> D[Fetch Usage APIs]
    B --> D
    D --> E[Render Table / JSON]
```

For browser-backed profiles and CLI OAuth providers, `ai-usage`:

1. **Decrypts** cookies from `~/Library/Application Support/Google/Chrome/<profile>/Cookies`
   using the **Chrome Safe Storage** key from your macOS Keychain (standard `v10`
   AES‑128‑CBC scheme). The live SQLite database is opened read-only so current,
   uncheckpointed WAL entries remain visible. Only cookies Chrome would send to `claude.ai` / `chatgpt.com` / `www.pixellab.ai`
   themselves are replayed — suffix lookalikes like `evilclaude.ai` are filtered out.
   Chunked session cookies are accepted only when their suffix is numeric (`.0`, `.1`, ...).
2. **Claude** — uses the `sessionKey` cookie to call
   `claude.ai/api/organizations/{org}/usage` → `five_hour` / `seven_day` `{utilization, resets_at}`.
   The same request adds `?cedar_ember=1` to read manual reset grants
   (`cedar_ember.grants[]` with `resets_left`, the windows they `clears`, whether they take this
   week's Fable usage out of the weekly limit (`gives_back_weekly`), `ends_at`, and `paused`).
   Claude Fable's own weekly window comes from the `limits[]` entry whose `kind` is
   `weekly_scoped`, whose `scope.model.display_name` is `Fable`, and whose `scope.surface` is
   `null` or missing. Responses without that entry fall back to `seven_day_overage_included`.
3. **Codex** — uses the `__Secure-next-auth.session-token` cookie to exchange for a Bearer
   token via `chatgpt.com/api/auth/session`, then calls `chatgpt.com/backend-api/wham/usage`
   → `rate_limit.primary_window` / `secondary_window`. The badge follows
   `limit_window_seconds`, not the position: up to 8 hours is `5h`, up to 2 days `1d`, up to
   14 days `1w`, and anything longer `1m`. ChatGPT Free and Go return a single 30-day window
   as `primary_window`, so they show `1m`. Manual reset counts come from
   `wham/rate-limit-reset-credits` (`available_count` and `credits[]`), fetched concurrently
   with a five-second limit; if that side request fails, the usage row stays and the count reads `?`.
4. **Antigravity** — tries three sources in order and uses the first one that answers. The
   first two return one row per model group, and stop after 15 seconds in total so that the
   third still has time to run.
   1. **The localhost quota server** of a running Antigravity.app, IDE, or `agy`. App/IDE
      processes are authenticated with the `--csrf_token` value from their process arguments.
      `agy` up to 1.5.31 exposes a tokenless endpoint; later versions require a CSRF token
      that `ai-usage` does not look for. Process and listening-port discovery runs
      asynchronously: each `ps` / `lsof` command has a one-second timeout and is terminated on
      timeout or cancellation. This source, including discovery, is capped at five seconds.
   2. **`agy usage --json`**, for `agy` 1.5.28 or later found on `PATH` or in `~/.local/bin`.
      Older versions and other commands with the same name, such as the IDE's launcher, are
      skipped. `agy login --status` runs first, so a signed-out `agy` is never asked for usage.
      `agy` reads its own credentials, does not have to be running, and is started in `/` so
      that it does not pick up the current project. Setting `[antigravity].token_path` turns
      this source off, because `agy` may be signed in to a different account.
   3. **Google's `cloudcode-pa.googleapis.com/v1internal:retrieveUserQuota`**, with the OAuth
      token from `~/.gemini` or `[antigravity].token_path` (refreshed as needed). If this fails
      as well, the row shows why `agy` failed, or the OAuth error when no usable `agy` was found.

   When several buckets in a group share a window, the most constrained one is displayed. The
   OAuth response has no groups, so it becomes a single row for its most constrained bucket.
   Both nested and flat `remainingFraction` shapes are read, and buckets without a numeric
   value are skipped. Grouped quotas are labeled `1w` / `5h` from their actual window, while
   the OAuth fallback's daily quota is labeled `1d`.
   Token refresh requires Antigravity's OAuth client, discovered from Antigravity.app or
   supplied through `ANTIGRAVITY_OAUTH_CLIENT_ID` and `ANTIGRAVITY_OAUTH_CLIENT_SECRET`.
   An expired token file alone is insufficient when neither source is available.
5. **PixelLab** — reads the `supabase-auth-token` cookie from `www.pixellab.ai` in either
   the legacy URL-encoded JSON-array form or Supabase's `base64-` + unpadded Base64URL
   object form, refreshing
   the access token via `supabase.pixellab.ai/auth/v1/token` if it has expired, then calls
   `api.pixellab.ai/get-account-data` (monthly `imageGenerated / imageAmount` + prepaid
   `credits`) and `api.pixellab.ai/get-subscription` (plan name + `generation_reset_date`).
   The monthly quota renders in the long-window column with a `1m` badge (rather than the
   usual `1w`) so it isn't mistaken for a weekly reset. Since PixelLab has no rolling
   5-hour window, the 5-hour slot is collapsed and the long-window slot expands into a
   wider bar spanning the same total width as the two-slot layout.
6. **Grok** — reads OAuth credentials from `~/.grok/auth.json` (written by `grok login`),
   choosing the newest complete credential by its full RFC 3339 creation time, including
   fractional seconds, when the file contains multiple entries and
   ignoring incomplete entries, then refreshing the access token
   via `auth.x.ai/oauth2/token` (`refresh_token` grant, public
   OAuth client — no secret) when it is about to expire. Calls
   `cli-chat-proxy.grok.com/v1/user?include=subscription` for the plan (`subscriptionTier`
   → falls back to `Free`) and `cli-chat-proxy.grok.com/v1/billing?format=credits` for the
   current credit period. The period type sets the `1w` or `1m` badge and its end sets the
   reset countdown. Only `creditUsagePercent` supplies a usage percentage, and an explicit
   `0` counts. When it is missing for a Free account (`subscriptionTier` is `null`), no
   long window is built: Free accounts are limited by a model-specific rolling 24-hour
   token limit, and nothing shows that this limit recovers when the credit period ends.
   When it is missing for a paid plan, or the response has no `subscriptionTier`, the
   period and reset stay and the usage reads `usage unknown` rather than an invented 0%.
   A model-specific free-limit refusal in the CLI log from the last 24 hours is shown as
   history: its age and time, and the token counts the server reported. That count is not
   live; it stayed the same across refusals 21 hours apart. Checking the live state would
   take a model request, which spends quota. The refusal is therefore never turned into a
   usage rate, a reset time, or an estimated recovery time. Successful inference logs
   lack a model name, so they cannot safely clear a model-specific rejection.

## Cloudflare and retries

`claude.ai` and `chatgpt.com` sit behind Cloudflare, so the HTTP client ([`wreq`](https://crates.io/crates/wreq)) emulates Chrome's TLS/HTTP2 fingerprint and replays the profile's `cf_clearance` cookie — a plain HTTP client just gets a `403`. Transport failures and HTTP `408` / `429` / `5xx` responses use the same bounded retry policy for GET and POST requests, with a 20-second deadline per provider job. Once a token refresh has been sent for a provider, its remaining failures are *not* retried: ai-usage never writes a rotated refresh token back, so replaying that fetch would resend a token the server may already have rotated away.

## Disk usage

The `--tui` disk panel and `ai-usage --disk` read each volume's capacity locally through Foundation's `NSURL` volume resource values. Nothing is sent over the network. Disk usage is not part of the usage `--json`, the table, `--statusline`, or the shared usage cache; `--disk` prints it separately ([Disk usage output](cli-reference.md#disk-usage-output)).

- **Total**: the volume's total capacity.
- **Available**: the capacity available for important usage. This is the figure Finder reports as available, and it includes purgeable space.
- **Free**: the space that is free right now.
- **Purgeable**: available − free. This is an estimate and is not guaranteed to match Finder's purgeable figure exactly.

Used space is total − available, so the percentage matches how full Finder considers the disk. Volumes that do not report capacity for important usage (for example, some external or Time Machine disks) show available = free and no purgeable part. Sizes use decimal units like Finder (1 GB = 1,000,000,000 bytes). The percentage reads 0% or 100% only when the disk is exactly empty or full.

The startup disk (the volume mounted at `/`) is always the first row, labeled with the volume name macOS reports, such as `Macintosh HD`. Volumes from `[tui].disk_mounts` follow in the listed order. The panel title doubles as the legend: `Disk · █ used ▒ purgeable ░ free`. Each row shows the volume name, a bar, the used percentage, and text such as `70.8 GB available of 494.4 GB · 13.1 GB free · 57.7 GB purgeable`. The used segment and the percentage take their color from the used percentage, using the same four colors as the quota bars: green below 80%, yellow from 80%, orange from 90%, and red from 95%. The percentage is also bold from 90%. The purgeable segment is gray and the free segment is dim. Volume names and the size text are gray, the age of stale values and `reading…` (shown until a volume's first value arrives) are dim, `no response` is yellow, and `unavailable: …` is red. The glyphs keep the segments distinguishable without color, and `--no-color`, `NO_COLOR`, and `TERM=dumb` turn off colors and bold text as elsewhere in the TUI. Narrow terminals keep the bar and shorten the text after it in steps, from the full breakdown down to the available size and finally to the percentage alone.

Reads run on a background thread, so drawing and key handling never wait for them. The first read starts when the TUI opens, and each volume is read again 30 seconds after its previous read finishes, independently of the one-minute usage refresh. At most one read per volume runs at a time. If a read takes longer than 2 seconds, the row shows `no response`, or keeps the last values with their age (for example `· 3m ago`). Quitting never waits for a stuck read. A failed read also keeps the last values with their age. With `--tui --input`, account usage comes from the saved file, but disk values are always read live from this Mac.

`ai-usage --disk` prints the same rows without the dashboard. The bar, percentage, size text, and colors come from the same code as the panel, so the two cannot disagree. Because the terminal width is unknown, `--disk` always uses a 20-cell bar and the most detailed text. It reads each volume once, each on its own background thread, and waits at most 2 seconds for all of them together. A volume that has not answered by then is reported as `no response`, and the process exits without waiting for that read. If reading a volume fails unexpectedly (the reader panics), both the panel and `--disk` report it as a failed read rather than as a read that never returns.

`[tui].disk_mounts` and `--mount` entries are checked against the system mount table before any query, and network volumes are never queried, so an unreachable share cannot stall the TUI or `--disk`. See [Configuration](configuration.md#configuration-options) for what an unmounted or network entry shows.

## Privacy

Nothing leaves your machine except authenticated usage requests to Anthropic, OpenAI, Google, PixelLab, and xAI. No tokens or cookies are printed or stored.
