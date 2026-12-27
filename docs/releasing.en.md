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

## One-time setup

GitHub Actions authenticates through npm Trusted Publishing, so no token is stored in the repository. Set it up once on your own machine. You need npm 11.15 or later and two-factor authentication enabled on your npm account:

```bash
npm login
node npm/trust.mjs
```

This allows `release.yml` in `congwa/cowwt` to publish all six packages. The first package opens your browser for two-factor authentication. Choose to skip it for the next 5 minutes so you are not asked again for the others.

**Publish successfully within two days of the setup, or it expires.** Run it only when you are ready to release a new version. After one successful release it stays valid.

npm allows trusted publishing only for packages that already exist. To add a platform later, build the new package with `npm/build.mjs`, run `npm login`, publish it once from your machine with `npm publish <directory> --access public`, and then set it up.

## Every release

```bash
scripts/release.sh 0.1.1
```

This updates the version, renames the "Unreleased" section of [CHANGELOG.md](../CHANGELOG.md) to it, then commits, tags, and pushes. That section appears at the top of the GitHub Release. GitHub Actions runs all tests on every platform first, and builds and publishes only if they pass. If the tag and the version in `Cargo.toml` differ, nothing is published to npm.

After users run `npm install -g cowwt@latest`, the next `git worktree add / remove / prune` or `cowwt` command switches to the new version. They do not need to run `cowwt setup` again.

If publishing to npm fails halfway, wait a few minutes and rerun the failed job. Packages that are already published are skipped. The main `cowwt` package goes last, and only after all five platform packages can be downloaded. When GitHub has no free machine, a job is cancelled after about 15 minutes in the queue. [rerun.yml](../.github/workflows/rerun.yml) reruns it automatically, up to 19 times, for a total wait of about five hours including the first attempt. Real test or build failures are not rerun.

Prerelease versions, which contain a `-`, use the `next` tag and do not affect the default install.

## Local checks

```bash
cargo build && node npm/test.mjs target/debug/cowwt
```

This runs through install, setup, upgrade, and removal in a temporary directory with a local registry, without contacting npm. `node npm/publish.mjs <directory> --dry-run` previews what would be published.
