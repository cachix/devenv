# Releasing devenv

## Choose a version

Use `MAJOR.MINOR.PATCH` for every stable release. Each component is a
non-negative integer without leading zeroes. Include the final `.0` when the
patch number is zero. See the [Semantic Versioning specification](https://semver.org/).

Compare devenv's public interfaces, including the CLI and documented
configuration, with the previous release to choose the bump.

- **Major** for incompatible changes. Reset minor and patch to zero.
- **Minor** for backward-compatible features or public interface deprecations.
  Reset patch to zero.
- **Patch** for backward-compatible fixes.

## Prepare the release

Start from an up-to-date `main`. In the development shell, set `version` to the
chosen version, for example `version=3.8.0`.

1. Run `cargo set-version "$version"` to set the workspace version in `Cargo.toml`.
2. Check the latest SecretSpec release with
   `gh release view --repo cachix/secretspec --json tagName --jq .tagName`.
   Set `secretspec_version` to the release version with the `v` prefix removed.
   Update the dependency requirement in `Cargo.toml` if needed, then run
   `cargo update -p secretspec --precise "$secretspec_version"`.
3. Run `cargo check` to refresh `Cargo.lock`, then run
   `devenv tasks run devenv:crate2nix` to regenerate `Cargo.nix`.
4. Finalize the unreleased section in `CHANGELOG.md` with the chosen version
   and release date, for example `## 3.8.0 (YYYY-MM-DD)`. Add an unreleased
   heading for the next patch above it, for example `## 3.8.1 (unreleased)`.
5. For a major or minor release, write a blog post under
   `docs/src/content/docs/blog/YYYY/MM/DD/`. Follow the existing posts for the
   dated URL, frontmatter, format, and style.

## Publish the release

Commit the release changes and make sure the commit is on GitHub's `main`
branch. Set `release_commit` to that commit's SHA and `release_notes` to the
path of a file containing the changelog for this release.

Create the GitHub release and its tag. Use `v` followed by the full version
for both the tag and release title, for example `v3.8.0`.

```sh
gh release create "v$version" --target "$release_commit" \
  --title "v$version" --latest --notes-file "$release_notes"
```

## After publishing

1. Run `cargo set-version --bump patch` to move the workspace to the next patch.
2. Run `cargo check` and `devenv tasks run devenv:crate2nix` to refresh the lockfile
   and generated Nix dependencies.
3. Commit as `Next release is <new version>` and push the changes to GitHub.
4. Update the devenv package in nixpkgs at `pkgs/by-name/de/devenv/package.nix`.
