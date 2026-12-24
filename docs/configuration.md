# Configuration

`ai-usage` needs **no configuration**: it auto-discovers every Chrome profile that has a Claude, Codex, or PixelLab session, plus available Antigravity and Grok OAuth credentials. To pin *which* profiles appear, rename them, or limit providers, put a file at **`~/.config/ai-usage/config.toml`** (or `$XDG_CONFIG_HOME/ai-usage/config.toml`). `--config <PATH>` reads another file instead.

## Initial setup

Generate a starter config from your current sessions:

```bash
ai-usage --init-config
ai-usage --init-config --config ./config.toml
```

The second command chooses an explicit destination. Parent directories are created as needed. Existing files, including symbolic links, are never overwritten; the template is printed to stdout instead. Ambiguous Chrome display names are replaced with unique profile directory names in the generated config.

A template also lives at [`config.example.toml`](../config.example.toml).

## Example configuration

```toml
# Optional: highlight this account as active (default: auto-detected from
# CLAUDE_CONFIG_DIR/.claude.json — the Claude Code session's account).
# active_email = "home@example.com"

# Listing any [[profiles]] shows ONLY those, in this order.
[[profiles]]
match = "Work"                    # Chrome display name, or on-disk dir e.g. "Default"
label = "work"                    # optional: shown instead of the account email username
# providers = ["claude", "codex"] # optional Chrome-provider subset; default = all

[[profiles]]
match = "Home"
label = "home"

# Antigravity (Google's `agy`). Auto-discovered from ~/.gemini, Antigravity.app,
# or a running `agy` — config is optional. Use it only to relabel, pin a
# non-default token, or disable the row.
[antigravity]
# enabled = true                    # false to hide even when detected
label = "antigravity"               # optional row label
# token_path = "~/.gemini/antigravity-cli/antigravity-oauth-token"

# Grok (xAI's `grok` CLI). Auto-discovered when ~/.grok/auth.json exists
# (written by `grok login`). Config is optional and mirrors [antigravity].
[grok]
# enabled = true                    # false to hide even when detected
label = "grok"                      # optional row label
# auth_path = "~/.grok/auth.json"

# Exclude providers from table, JSON, statusline, TUI, and cached views.
# Excluded providers are not fetched. --only temporarily includes one again.
[providers]
exclude = ["antigravity"]           # subset of: claude / codex / antigravity / pixellab / grok

# --tui disk panel, and the volumes `ai-usage --disk` reads by default. The startup
# disk is always first; disk_mounts adds other local volumes by their exact mount
# point, in this order.
[tui]
# disk = true                       # false hides the disk panel (same as --no-disk)
disk_mounts = ["/Volumes/Archive"]  # extra local volumes after the startup disk
```

## Configuration options

| Option | Description | Default |
|--------|-------------|---------|
| `active_email` | Highlight this account's Claude row as active | Auto-detected from `CLAUDE_CONFIG_DIR/.claude.json` (or `~/.claude.json`) |
| `[[profiles]]` | Explicit list of profiles to show (empty = auto-discover all) | `[]` (auto) |
| `profiles[].match` | Chrome display name or on-disk directory (e.g. `Default`) | Required |
| `profiles[].label` | Display label instead of the account email username | Email username |
| `profiles[].providers` | Chrome-provider subset to show for this profile | Claude / Codex / PixelLab |
| `[antigravity].enabled` | Show the Antigravity row when detected | `true` |
| `[antigravity].label` | Row label for Antigravity | `antigravity` |
| `[antigravity].token_path` | Non-default OAuth token path. When set, `ai-usage` does not run the `agy` command | `~/.gemini/…` |
| `[grok].enabled` | Show the Grok row when detected | `true` |
| `[grok].label` | Row label for Grok | `grok` |
| `[grok].auth_path` | Non-default `auth.json` path | `~/.grok/auth.json` |
| `[providers].exclude` | Providers to omit from every output and skip during fetching | `[]` |
| `[statusline].hide` | Providers to omit from `--statusline` (still in `--json` / table) | `[]` |
| `[tui].disk` | Show the disk usage panel at the bottom of `--tui` (`--no-disk` takes precedence). Does not affect `--disk` | `true` |
| `[tui].disk_mounts` | Mount points of extra local volumes to show after the startup disk, in the `--tui` panel and in `--disk` without `--mount` | `[]` |

Precedence: **CLI flags > config file > auto-detection**.

`[providers].exclude` also filters older `--input` caches on every TUI refresh. `--only <PROVIDER>` temporarily includes that provider even when excluded. The older `[statusline].hide` setting remains statusline-only; `--statusline-hide` overrides that list but cannot reveal a provider excluded globally. Information commands (`--list-profiles` and `--init-config`) are unaffected.

Profile matching is case-insensitive, with directory names taking precedence over display names. Each provider is fetched at most once per Chrome directory. Separate entries for distinct providers can retain different labels; the first matching entry wins for a repeated provider. Repeated display-name entries prefer unused matching profiles in discovery order; use directory names to choose a specific profile when names overlap.

`--profile` and `--only` keep these per-provider entries: `--profile` shows the selected profiles with the same entries (and labels) as a run without it, and `--only codex` shows the Codex row under the entry that lists `codex`. Because `--only` takes precedence over `providers`, a provider that no entry lists for that directory still appears, under the directory's first entry. A profile selected with `--profile` but missing from the config uses the defaults.

`[tui].disk_mounts` adds local volumes to the `--tui` disk panel, after the startup disk and in the listed order. Each entry must be the exact mount point, such as `/Volumes/Archive`; a leading `~/` is expanded. Entries are checked against the system mount table before any disk query. A path that is not currently a mount point, including an unplugged disk, shows `unavailable: not mounted` instead of stale values. A network volume shows `unavailable: not a local volume` and is never queried, so an unreachable share cannot stall the TUI. Duplicate entries and `/` (the startup disk, always shown first) are ignored. `--no-disk` hides the panel even when `[tui].disk` is `true`. How the values are measured: [Disk usage](architecture.md#disk-usage).

`ai-usage --disk` reads the same volumes: the startup disk followed by `[tui].disk_mounts`. `--mount` replaces that list for one run, and the config file is then not read. `[tui].disk = false` and `--no-disk` only hide the TUI panel; they do not change what `--disk` reads. See [Disk usage output](cli-reference.md#disk-usage-output).
