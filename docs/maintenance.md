# Maintenance review record

Each section records a dependency update and code review. Changes address reproduced defects or behavior demonstrably incorrect from the code; suspected issues without that evidence are listed as unconfirmed observations and left unchanged.

## 2026-12-25 review

### Confirmed defects

| Reproduction | Evidence | Fix and regression coverage |
|---|---|---|
| Fetch Antigravity usage with `agy` 1.5.32 or later | The row failed with `no ~/.gemini Antigravity token found` while `agy` 1.6.4 was running. `agy` 1.5.32 removed its localhost HTTPS listener, the remaining HTTP listener answers 401 without a CSRF token, and `agy` keeps its OAuth token in the Keychain, so `~/.gemini` had no token file either | Add the public command `agy usage --json` as the second source ([ADR 0002](adr/0002-antigravity-usage-command.md)). When it fails, show the reason `agy` wrote to stderr. Setting `token_path` turns `agy` off, so results cached before and after setting it are not shared, and results saved by older versions are not reused. A fake `agy` script covers the version and sign-in checks, the time left for OAuth, the failure reasons, and how the executable is found |
| Show Codex usage for a ChatGPT Free or Go account | Every window longer than 8 hours was treated as weekly. Free and Go return only a 30-day window (`limit_window_seconds` 2592000) as `primary_window` ([Free example](https://github.com/Adolanium/hermes-resetwatch/issues/69), [Go example](https://github.com/ipangdz/claudexbar/issues/2)), so it was labeled `1w` and its reset color followed the weekly thresholds | Derive the kind from the window length. Results that older versions saved in the shared cache do not record the length and cannot be corrected after reading, so a new cache key makes them be fetched again. Test the example payload and both sides of each boundary; the payload test fails on the previous code |
| Pass a missing or malformed file to `--tui --input <PATH>` | The error had no path, so it did not say which file could not be read. `--statusline`, which reads the same file, names it | Share the loading function with `--statusline` and include the path. When an open TUI refreshes, its one-line header is cut off at the right, so the cause comes before the path. Test both a missing and a malformed file |
| Chrome's `Local State` contains malformed JSON or no profile list (`profile.info_cache`) | Read errors included the path, but these two errors did not | Include the path in both. The extended test fails on the previous code |

### Refactoring

astro-sight counted 854 functions with an average cyclomatic complexity of 1.99 and a maximum of 21. The module structure stays as it is; the changes remove duplication and make terminal-only code testable.

- `lib.rs`: starting the TUI, starting a fetch, and deciding whether every provider is excluded each live in one place. The retry delays are a parameter, so tests do not wait
- `render/tui.rs`: key handling moved to `App::handle_key` and can be tested without a terminal
- `test_support.rs`: holds the temporary directory and HTTP server used by the unit tests

### Added tests

The suite grew from 356 to 387 tests. Besides the regression tests above, the new ones cover:

- Grok's token refresh (the rotated refresh token, the new expiry, and when a new login is requested) and the search for a refusal at the end of the CLI log
- both shapes of the Antigravity token file, and the error for a missing field
- retry classification when a response body is cut off
- the number of retries, ending early when every provider is excluded, and skipping a broken cookie store
- TUI keys and scroll limits
- `--debug`, the config file under `XDG_CONFIG_HOME`, a machine without Chrome, and `--tui` without a terminal

Each of 28 deliberate mistakes in the code made a test fail.

### Dependencies

`depup --install --include-pinned` and `--refresh-lock` updated ten direct dependencies, including rusqlite 0.44.0, toml 1.2.3 and wreq 0.16.5, along with the transitive ones. mise now uses Rust 1.100.1 and CMake 4.5.1. The changes in rusqlite, toml and wreq were reviewed and needed no code changes. depup rolled back 26 transitive updates that were less than 14 days old.

`cargo audit` went from seven vulnerabilities and 15 warnings to no vulnerabilities and one warning. The resolved vulnerabilities were in serde_json, url, zstd and zstd-safe. The remaining warning reports that chrono is unmaintained (RUSTSEC-2026-0543); choosing a replacement was outside this review.

### Suggestions not adopted

codex also reviewed the changes. Findings whose evidence could be confirmed are part of the fixes and tests above. These were not adopted:

- Terminate the processes `agy` starts together with it when it times out. For `usage --json`, the official `agy` 1.6.4 started only short-lived `scutil` and `security` processes, and nothing was left behind when it was killed partway through. Terminating them together needs a separate process group, which would keep Ctrl-C in the terminal from reaching `agy`
- Give each candidate its own time limit for the version check. No `agy` that hangs on `--version` has been observed, and a short limit could skip a genuine `agy` on a slow machine
- Discard a `remaining_fraction` outside 0–1. The value is clamped today, so a remainder that went negative through overuse shows as 100% used, which matches the actual state
- Also check `status` and `command.name` in the output of `agy usage --json`. Output without quota data is already treated as a failure, and no case that displays a wrong window has been found

### Unconfirmed observations

- If both Codex windows are longer than 8 hours, the later one overwrites the earlier one. No such response has been observed
- A yearly Codex window would be labeled `1m`, because no kind matches it. No such response has been observed
- The localhost quota server may omit `remainingFraction` when nothing remains, in which case the window is not displayed. `agy usage --json` reports an explicit 0
- If `--init-config` fails partway through writing, an incomplete config file may remain. This was not reproduced
- `agy login --status` may succeed even though the saved sign-in has expired, and `agy usage` may then try to sign in again. Without any sign-in, `agy usage --json` exited with status 1 and did not start one. The expired state cannot be created without revoking a real sign-in, so it was not tested
- With `[antigravity].token_path` set, a running Antigravity.app or `agy` up to 1.5.31 still answers first and may be signed in to a different account. The order has always been this way and may be intentional, so it is unchanged

### Validation

`make ci` passed, including rustfmt, clippy with `-D warnings`, 362 unit tests, and 25 CLI tests. `cargo check --all-targets` also passed with Rust 1.99.1, matching `rust-version` in `Cargo.toml`. wreq still uses system-configuration 0.7.0.

A real `--json --refresh` run fetched two Claude and two Codex accounts. Antigravity was checked with `--only antigravity`: the percentage and reset time matched the output of `agy usage`, and the fetch took 7 to 9 seconds. Grok could not be fetched because its CLI was signed out. ChatGPT Free / Go accounts and PixelLab were not tested against live endpoints in this review.

In a pseudo terminal, the TUI exited with status 0 and restored the screen on `q`, Esc, and Ctrl-C. After the `--input` file was deleted while the TUI was open, the 80-column header showed the cause at the next refresh, 60 seconds later.

## 2026-10-19 review

### Confirmed defects

| Reproduction | Evidence | Fix and regression coverage |
|---|---|---|
| Display an account with both quota windows in a 48-column, 9-row TUI | The list has two inner rows, but the account item occupies four. Ratatui List omits items that do not fit; the pre-fix rendering test showed an empty account area | Flatten account lines into a Paragraph so the visible portion is rendered. Preserve account-based scrolling and `from X/Y`. Add a 48×9 rendering test |
| Set a TUI reset time 1–59 seconds in the future | Truncating seconds to minutes produces `0m`; the new boundary test failed with one second remaining | Display at least one minute before expiry. Cover expired, zero, 1/59/60/61-second, hour/day, missing, and invalid timestamp cases |

Enlarge the terminal vertically to see the lower lines of an account taller than the available area. Line-based scrolling was not added.

### Dependencies and review

`depup --install --include-pinned` updated Tokio to 1.53.2 and refreshed locked cc, libc, and mio dependencies. The mise toolchain now uses Rust 1.99.0 and CMake 4.4.4. No dependency major update required an API migration. depup returned status 2 because the previously locked indoc 2.0.8 and powerfmt 0.2.1 still fell inside its release-age interval; both retained their previous versions.

All source structure and references were reviewed with astro-sight. The maximum cyclomatic complexity of 20 remains in CLI and TUI control flow, so a broad refactor was unnecessary. A Claude consultation supported localized display fixes. `generated_at` means report generation time, not fetch time; a proposal to add fetch timestamps was left outside this defect fix.

### Validation

`make setup`, `make ci`, and `make build` passed, including rustfmt, clippy with `-D warnings`, 253 unit tests, and 15 CLI tests. New CLI coverage confirms that concurrent processes and subsequent output formats share a failed OAuth refresh with HTTP 503, making only one refresh request. `cargo audit` reported zero vulnerabilities or warnings; wreq still uses system-configuration 0.7.0.

A real `--json --refresh` run fetched Claude and Codex successfully with empty stderr. Grok's OAuth refresh was rejected with HTTP 400 (`Invalid or unknown refresh token`). Antigravity and PixelLab were not tested against live endpoints in this review.

A 48×9 PTY smoke test also verified visible account and quota text, exit status 0 on `q`, and empty stderr.

## 2026-10-15 review

### Confirmed defects

| Reproduction | Evidence | Fix and regression coverage |
|---|---|---|
| PixelLab returns `imageAmount: 100` with a missing, null, or nonnumeric `imageGenerated` | Parsing failures became `0.0`, presenting unknown usage as measured zero. The new test failed with `Some(0.0)` instead of `None` | Calculate the percentage as an `Option`, preserving the monthly window and reset time. Test missing, null, invalid, and explicitly zero generation counts |
| A TUI refresh reduces three accounts to one after scrolling to the third account | The offset was not corrected on refresh; the rendering test reproduced `from 3/1` | Clamp the offset on refresh and draw. Test shrinking to one account and then zero |
| Decline Keychain access with only Chrome providers selected, then rerun within 15 seconds | The cached credential error bypassed Keychain access and the fatal-error check. The second run returned an error row with exit status 0 instead of repeating the original failure | Mark credential-read errors with `CredentialError` and do not cache them. Test wrapped errors and consecutive real CLI invocations using a fake `security` command |
| Cookie DB access or cache persistence fails while the TUI is drawing | Direct `eprintln!` calls alter the terminal outside ratatui's differential rendering | Deliver warnings to stderr normally and to an instance-owned queue in TUI mode. Render them in the header. Test worker sharing, draining, rendering, and preservation of fetched results after cache-write failure |

### Dependencies and structure

`depup --install --include-pinned` updated the direct comfy-table dependency from 8.0.0 to 8.0.1 and refreshed transitive dependencies, including async-compression and compression-codecs, adding Brotli 9. The [official changelog](https://github.com/dropbox/rust-brotli/blob/master/README.md) describes allocator API changes; AST analysis confirmed there are no direct uses here. Context7 was unavailable, so official upstream documentation was used.

depup rolled newer candidates back under its release-age policy but returned status 2 because the previously locked indoc 2.0.8 and powerfmt 0.2.1 already fell inside that interval. Both retained their previous versions. The mise-managed Rust 1.98.1 and CMake 4.4.3 were kept.

All source modules were inspected with astro-sight. The maximum cyclomatic complexity of 20 comes from CLI and TUI dispatch; a broad refactor was unnecessary. A Claude consultation supported localized fixes. Only warning delivery was extracted into `diagnostics.rs`, with no new process-global mutable state.

### Deferred observation

Claude suggested removing PixelLab token refresh because reuse would necessarily revoke the session. The [official Supabase session documentation](https://supabase.com/docs/guides/auth/sessions#what-is-refresh-token-reuse-detection-and-what-does-it-protect-from) includes an exception for reuse of the active token's parent, so that scenario does not prove revocation. The refresh path was retained. Grok reuse rules also require confirmation from the actual provider contract and were left unchanged.

### Validation

`make setup`, `make ci`, and `make build` passed, including rustfmt, clippy with `-D warnings`, 251 unit tests, and 14 CLI tests. `cargo audit` reported zero vulnerabilities or warnings; wreq still uses system-configuration 0.7.0.

A real `--json --refresh` run fetched Claude, Codex, and Grok successfully with empty stderr. Antigravity and PixelLab were not tested against live endpoints in this review. A PTY smoke test used a malformed Cookie DB and a local fake OAuth server to verify the warning appears inside the TUI, stderr stays empty while drawing, and `q` exits successfully. Additional coverage verifies that lock failures never trigger an unlocked fetch.

## 2026-10-08 review

### Confirmed defects

| Reproduction | Evidence | Fix and regression coverage |
|---|---|---|
| Pipe output into a reader that stops early, such as `ai-usage --json \| head -n 5` or `ai-usage --statusline --input <PATH> \| true` | `print!` / `println!` panic when stdout reports `EPIPE`, so the command printed `failed printing to stdout: Broken pipe` and exited with status 101 | Write rendered output through `render::write_stdout` and return I/O errors to `main`, which ends quietly with status 0 on a broken pipe. A CLI test hands the binary a pipe whose reader is already closed, for both the cached statusline and `--list-profiles` |
| Render the statusline with `--reset-at` when a Claude or Codex row has no future long-window reset time (unknown, already passed, or no long window) | The manual-reset `R:` segment follows the optional ` (MM/DD HH:MM)` date, so it started 14 columns further left on rows without that date. The statusline otherwise keeps its columns aligned, including the `--reset-at` date itself | Reserve the date's width on those rows when `--reset-at` is set. A unit test compares the `R:` column across dated, undated, passed, short-only, and long-only rows |
| Configure two `[[profiles]]` entries for one directory with different `providers` (a `claude` entry labeled `claude-label` and a `codex` entry labeled `codex-label`), then run with `--profile <dir>` or `--only codex` | `--profile` used only the first matching entry, so the Codex row disappeared. `--only` was applied before the entries divided the providers, so the Codex row was labeled `claude-label`. Both contradict the documented per-provider entries | Bind each entry to one profile, give each provider to the first entry that lists it, and apply `--only` afterwards (it still overrides `providers`). `--profile` reuses the same bindings. A unit test covers no filter, `--profile`, `--only`, both together, a provider no entry lists, and an unconfigured profile |

Fixes and unit tests are in `src/main.rs`, `src/render.rs`, `src/render/statusline.rs`, and `src/render/table.rs`; CLI coverage is in `tests/statusline_cache.rs`. The previous binary was confirmed to panic with status 101 on the closed pipe and to misalign `R:` by 14 columns; the per-provider test fails on the previous `build_targets` for both `--profile` and `--only codex`.

### Refactoring

JWT payload decoding was repeated in four functions across `codex.rs`, `grok.rs`, and `pixellab.rs`; it now lives in `src/jwt.rs`. The identical `~/` expansion in `antigravity.rs` and `grok.rs` moved to `config::expand_home`. Behavior is unchanged: the existing tests still pass, and new tests cover padded and unpadded payloads, malformed tokens, and path expansion. The highest cyclomatic complexity (`run`, 15) comes from dispatching the CLI modes and was left as is.

### Added test coverage

A local HTTP/1.1 server now checks how `get_json`, `post_json`, and `post_form` classify responses (retryable 503, 429, a connection closed before responding, and the Cloudflare challenge; non-retryable 401 and malformed JSON) and which headers they send. Cookie loading is tested end to end: schema v24 hash stripping, older schemas, unrelated hosts, and a path containing a space, `?`, and `#`. `--init-config` generation is tested through the CLI. Manual-reset parsing and rendering gained boundary tests: empty grants, unknown scopes, duplicate credit IDs, a missing status, year display, failed rows, and the table column.

### Dependencies

`depup --install --include-pinned` found no direct dependency updates within its two-week release-age policy. Transitive crates published at least two weeks earlier were updated in `Cargo.lock`: libredox 0.1.25, lru 0.18.5, and thiserror / thiserror-impl 2.0.21. Newer candidates such as tokio 1.53.2 and toml 1.1.7 wait for a later update under the same policy.

### Unconfirmed observations

- When the Codex reset-credit list is shorter than `available_count`, the count reads `?` instead of `available_count`. A third-party document says the backend may cap the list; showing an unknown count is the intended conservative behavior and is fixed by a test.
- Codex waits for the reset-credit side request (up to five seconds) even after the usage request has failed, so repeated retryable failures use more of the 20-second job deadline.
- Accounts without the manual-reset feature may show `full ?` indefinitely if Claude omits `cedar_ember` or the Codex endpoint returns 403 or 404.

These need evidence from real responses and were left unchanged.

### Validation

`make ci` passed rustfmt, clippy with `-D warnings`, 213 unit tests, and eight CLI tests. `cargo audit` reported no vulnerabilities across 241 dependencies, and wreq still uses system-configuration 0.7.0.

## 2026-10-04 review

Confirmed defects from the October 2026 dependency update and code review. The entire source tree was inspected through AST analysis. Changes address reproduced defects or behavior demonstrably incorrect from the code; complexity alone did not justify refactoring.

### Confirmed defects

| Reproduction | Evidence | Fix and regression coverage |
|---|---|---|
| Render a cache containing multiple providers with `--statusline --input <PATH> --only codex` | The cache path never inspected `--only`, so the same filter behaved differently from a fresh fetch | Filter accounts before rendering. Real CLI tests cover filtering, hiding the selected provider, and no filter |
| Use scientist/family emoji, flags, or combining characters in a statusline label | Summing character widths overcounts sequences displayed in two columns. Truncation can split a grapheme and change the rendered text | Measure whole-string display width and truncate only at grapheme boundaries. Tests cover emoji sequences, boundaries, and combining characters |
| Store complete Grok entries created at `.100` and `.900` within the same second | Converting creation times to Unix seconds erased their ordering, allowing an older entry to win by key order | Compare full timestamps with fractional seconds. Test with the older entry sorted first |
| Render a terminal table with `--no-color`, nonempty `NO_COLOR`, or `TERM=dumb` | Color control reached only the statusline; service, quota, error, and active cells were always styled | Pass the shared color decision to the table. Force styling in tests to check ANSI output independently of TTY detection |
| Antigravity discovery encounters a stalled `ps` or `lsof` | Synchronous `.output()` blocked the async runtime thread, preventing an outer async timeout from interrupting discovery or reaching OAuth fallback | Use asynchronous subprocesses, individual one-second deadlines, and termination on cancellation. Tests cover output, failure, missing executable, and a long sleep interrupted by a short deadline |
| Run `--init-config --config ./alternate.toml`, or create the destination between its existence check and write | Initialization ignored the specified path. A file created after the check was overwritten; a dangling symlink was followed and its target written | Use the specified path with exclusive `create_new(true)` creation. Print the template when it exists. CLI tests cover parent creation and preservation of files and dangling symlinks |
| Chrome profiles share a display name and multiple config entries use that name | Each entry selected the same first profile, omitting other profiles and creating concurrent fetches of the same provider with the same cookies | Prefer unused matching directories and deduplicate by directory/provider. Preserve distinct provider settings and labels; generate unique directory matches. Tests cover duplicate names/settings, name-directory collisions, and separate provider settings |

Fixes and unit tests are in `src/main.rs`, `src/render/statusline.rs`, `src/render/table.rs`, `src/grok.rs`, and `src/antigravity.rs`; CLI coverage is in `tests/statusline_cache.rs`. Cache filtering, emoji width, and subsecond Grok ordering were also verified to fail before their fixes.

### Dependencies and build tools

`depup --install --include-pinned` updated clap to 4.6.7 and toml to 1.1.6. No major library update was required. unicode-segmentation 1.13.3, already a transitive dependency, became a direct dependency for grapheme boundaries. Tokio's `process` feature supports asynchronous discovery.

CMake is now managed by `mise.toml` and was updated through depup to 4.4.3. Local setup and CI use that same pinned version. Rust remains at 1.98.1.

### Unconfirmed observations

The long-term effects of refreshing without saving tokens, login guidance for OAuth HTTP 400, terminal control characters in labels/API errors, and compatibility with future cache window kinds need additional specification or input evidence and were left unchanged. Cloudflare body classification and OAuth client extraction were also left unchanged without concrete misclassification or extraction failures.

### Validation

`make ci` passed rustfmt, clippy with `-D warnings`, 183 unit tests, and five CLI tests. `cargo audit` reported no vulnerabilities across 242 dependencies. wreq still uses system-configuration 0.7.0. `make build` and real-account Claude/Codex API fetches also succeeded. Live checks of other providers require credentials and local setup; these checks do not establish success for every provider. Personal execution data was not copied into public documentation.

actionlint 1.7.12 retained outdated input definitions for `actions/create-github-app-token@v3`, incorrectly rejecting `client-id`. The [official action.yml](https://github.com/actions/create-github-app-token/blob/v3/action.yml) accepts `client-id`, while `app-id` is deprecated and optional. Rerunning with only those two diagnostics excluded passed; no permanent exclusion was added to the workflows or lint configuration.
