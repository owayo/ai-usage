# 0002. Read Antigravity usage with `agy usage --json`

**Accepted**

ai-usage read Antigravity's quota per model group from the localhost server of a running `agy`. `agy` 1.5.32 removed the HTTPS listener of that server, and the remaining HTTP listener rejects requests without a CSRF token. `agy` also keeps its OAuth token in the Keychain, and writes a file under `~/.gemini` only when the Keychain is unavailable. With a current `agy` and no such file, neither the localhost server nor the OAuth fallback returns any usage.

When the localhost server does not answer, ai-usage now runs `agy usage --json`. It is a public command, `agy` handles its own credentials, and it works while `agy` is not running. We could instead recover the CSRF token or read the Keychain entry of `agy`. Both depend on internals that change between releases, and the Keychain entry would hand ai-usage a credential it does not need.

Together with its version and sign-in checks, the command took 6 to 10 seconds in our measurements, while the localhost server answers in well under a second. The server therefore stays first for Antigravity.app and `agy` up to 1.5.31. The command runs only for `agy` 1.5.28 or later that is already signed in. An older version may take `usage` as a prompt and spend quota, and a signed-out one must not start a sign-in from a usage display. It does not run when `token_path` is configured, because `agy` may be signed in to a different account.

Revisit this decision when `agy` offers a faster official source, when the JSON output changes, or when Antigravity.app stops serving the localhost endpoint.
