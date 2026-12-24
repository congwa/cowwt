# Releasing

[简体中文](releasing.md) | **English**

Pushing a `v*` tag makes [release.yml](../.github/workflows/release.yml) run the tests, build all five platforms, create a GitHub Release, and then publish the npm packages. A version number can be used only once on npm and cannot be overwritten.

## npm packages

| Package | Contents |
| --- | --- |
| `cowwt` | Launcher script that lists the five packages below as optional dependencies |
| `cowwt-darwin-arm64`, `cowwt-darwin-x64` | macOS binaries |
| `cowwt-linux-arm64`, `cowwt-linux-x64` | Linux binaries (statically linked, work on any distribution) |
| `cowwt-win32-x64` | Windows binary |

Only the package for the current platform is downloaded, and no install scripts run.

## Before the first release

1. Create a granular access token on npm with read and write (publish) permission, and check "Bypass two-factor authentication".
2. Save the token as a GitHub Actions secret. This command prompts you to paste it, so it stays out of your shell history:

   ```bash
   gh secret set NPM_TOKEN --repo congwa/cowwt
   ```

After the first successful release, consider configuring a Trusted Publisher on npm for each of the six packages: repository `congwa/cowwt`, workflow `release.yml`, with `npm publish` allowed. Once the next release works, delete `NPM_TOKEN` and revoke the token on npm.

## Every release

```bash
scripts/release.sh 0.1.1
```

This updates the version, commits, tags, and pushes. GitHub Actions runs all tests on every platform first, and builds and publishes only if they pass. If the tag and the version in `Cargo.toml` differ, nothing is published to npm.

After users run `npm install -g cowwt@latest`, the next `git worktree add / remove / prune` or `cowwt` command switches to the new version. They do not need to run `cowwt setup` again.

If publishing to npm fails halfway, rerun the failed job. Packages that are already published are skipped. Prerelease versions, which contain a `-`, use the `next` tag and do not affect the default install.

## Local checks

```bash
cargo build && node npm/test.mjs target/debug/cowwt
```

This runs through install, setup, upgrade, and removal in a temporary directory with a local registry, without contacting npm. `node npm/publish.mjs <directory> --dry-run` previews what would be published.
