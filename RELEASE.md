# Releasing devenv

## Choose a version

Use `MAJOR.MINOR.PATCH` for every stable release, including the final `.0`
when the patch number is zero. See the [Semantic Versioning specification](https://semver.org/).

Compare devenv's public interfaces, including the CLI and documented
configuration, with the previous release to choose the bump.

- **Major** for incompatible changes. Reset minor and patch to zero.
- **Minor** for backward-compatible features or public interface deprecations.
  Reset patch to zero.
- **Patch** for backward-compatible fixes.

## Prepare the release

Invoke Claude with `/release <version>`, for example `/release 3.8.0`.
Use the same three-part version in `Cargo.toml` and the release heading in
`CHANGELOG.md`. Prefix it with `v` for the Git tag and GitHub release title,
for example `v3.8.0`.
