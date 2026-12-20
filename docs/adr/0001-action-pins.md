# 0001. Pin GitHub Actions to commits

**Accepted**

The macOS CI and release jobs both set up Rust and CMake. CI uses mise-action v4 and Release uses v5. Pinning the two majors separately keeps a CI upgrade independent of the release build.

External actions use a full commit SHA with the release version in a comment. A major tag would pick up patches automatically, but moving that tag changes the code executed by a rerun of the same workflow. Pinning makes each update a reviewable diff and requires us to track patches.

When upgrading mise-action, verify that both jobs still install the versions in `mise.toml` with the same release-age and cache settings. Revisit the split between majors when CI has been tested with v5.
