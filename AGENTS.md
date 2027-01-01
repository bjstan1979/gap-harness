# Release maintenance

- For user-visible fixes, features and compatibility changes, update `CHANGELOG.md` under `## [Unreleased]` in the same change. Describe the effect for users, not the implementation. Do not rewrite published entries.
- Do not bump for each commit. When preparing a release, use `python3 scripts/release.py bump patch|minor|major` (choose one: compatible fixes, compatible features, breaking changes). Review and commit `Cargo.toml`, `Cargo.lock` and `CHANGELOG.md` together.
- Run `python3 scripts/release.py check` for ordinary changes, or `python3 scripts/release.py check vX.Y.Z` for a release. See the README for the full checks. Pushing a version tag publishes binaries; only do so when explicitly asked.
