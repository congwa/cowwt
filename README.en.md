# cowwt

**Stop `git worktree` from eating your disk.**

[简体中文](README.md) | **English**

Every time you create a worktree, plain git writes a full new copy of your files. cowwt uses copy-on-write so that worktrees share the same data and only your changes take up space. In our test, that cut the extra disk use from about 157 MB to about 8 MB. Worktrees are also created faster, with dependencies and build caches already in place.

![Comparison: creating 5 worktrees takes 822 MB and 7.1 seconds with plain git, or 42 MB and 2.3 seconds with cowwt](docs/media/demo.en.gif)

Two commands to get started:

```bash
npm install -g cowwt
cowwt setup
```

After that, keep using `git worktree` and your AI coding tools exactly as before.

## What it solves

With several worktrees open, your disk holds several nearly identical copies of the source. Installing `node_modules`, `target` and `.venv` again in each one multiplies that further, and you wait for the reinstall and a cold build every time.

cowwt points the new worktree at data blocks that already exist, then lets git itself verify and finish the job:

- **Almost no extra disk space**: identical content is stored once, and new space is allocated only for the parts you change. Dependency and build directories are shared the same way.
- **Source files are fully equivalent to plain git**: output, exit codes, branches and file contents all match. Uncommitted changes in the source worktree are not carried over.
- **Caches work right away**: ignored dependency and build directories are brought along, and absolute paths inside them are corrected.
- **Fully isolated**: copy-on-write guarantees that writes in one worktree never affect another.
- **Falls back automatically**: if any acceleration step fails, cowwt cleans up and uses a normal git checkout instead.

Measured on an Apple silicon Mac with a synthetic repository of 20,000 source files (plus 60,000 `node_modules` files):

| Operation | Extra disk space | Time |
| --- | --- | --- |
| Plain `git worktree add` (no dependencies) | about 157 MB | 1.60 s |
| cowwt, source only | about 8 MB | 0.49 s |
| cowwt, including `node_modules` | about 30 MB | 1.38 s |

Whether data can be shared depends on the file system; see [Platform support](#platform-support).

Once cowwt has taken over, every other git command takes about 1.3 ms longer.

## Installation

We recommend npm (requires Node.js 18 or later). It works on macOS, Linux, and Windows:

```bash
npm install -g cowwt
cowwt setup
```

Open a new terminal and you are done. `cowwt setup --dry-run` previews the changes first, and `cowwt doctor` checks the status at any time.

To upgrade later, run `npm install -g cowwt@latest`. You do not need to run `cowwt setup` again.

From version 0.1.1, messages are shown in English unless your terminal or system language is Chinese. Version 0.1.0 shows Chinese only.

### Without Node.js

On macOS and Linux:

```bash
curl -fsSL https://raw.githubusercontent.com/congwa/cowwt/main/scripts/install.sh | sh
```

Windows (PowerShell):

```powershell
irm https://raw.githubusercontent.com/congwa/cowwt/main/scripts/install.ps1 | iex
```

Or from source, inside a clone of this repository (requires Rust 1.89 or later):

```bash
cargo install --path crates/cowwt-cli
```

Then run `cowwt setup` to enable it, as above.

## What setup does

1. Places an entry named `git` in `~/.cowwt/shims` (`%LOCALAPPDATA%\cowwt\shims` on Windows) and puts it first in `PATH` through your shell startup files. Only `git worktree add / remove / prune` is handled by cowwt; every other command goes straight to the real git.
2. Registers a `post-checkout` hook in the global git configuration. It covers tools that call the real git directly instead of going through `PATH`: git checks out the source files normally, then the caches are filled in automatically. It is a config-based hook (git 2.54 or later), so it does not occupy `core.hooksPath` and does not interfere with hooks the repository already has.

Options:

| Option | Effect |
| --- | --- |
| `--no-shim` | Do not take over `git`; only enable the `git cow` subcommand |
| `--no-git-hook` | Do not register the fallback hook |
| `--claude-hook` | Let cowwt's hook handle worktree creation in Claude Code |
| `--cursor <repo>` | Write `.cursor/worktrees.json` in that repository |
| `--system-path` | Windows: also adjust the system-level `PATH` so that GUI programs are covered |

Claude Code already creates worktrees with the git found in `PATH`, so it is covered by default and usually does not need `--claude-hook`. Registering that hook replaces Claude Code's built-in logic, and worktrees are no longer cleaned up automatically when a subtask ends. Enable it only if Claude Code bypasses `PATH`.

## Everyday use

Use git as usual:

```bash
git worktree add ../feat-login -b feat/login
git worktree remove ../feat-login
```

To get completely native behavior for one command:

```bash
COWWT_BYPASS=1 git worktree add ../raw
```

Explicit commands are available too. `cowwt` and `git cow` are equivalent:

| Command | Effect |
| --- | --- |
| `git cow add -b feat/pay` | Create a worktree; the path is optional |
| `git cow add --strict …` / `--warm …` | Choose whether to bring caches along, for this run only |
| `git cow remove --warm <path>` | Hand the caches over to the warm baseline before removing; if any is missing, older or does not match the lock files, report an error and keep the worktree |
| `git cow add --verify …` | Check the content of every file again after cloning |
| `git cow compact --all` | Make existing worktrees share identical content with the main worktree |
| `git cow recover list` / `restore` / `drop` | View, put back or delete files that cowwt kept |
| `git cow baseline refresh` / `status` / `clear` | Update the warm baseline / show how it compares to each worktree / clear it |
| `git cow baseline refresh --from <path>` | Update the warm baseline from the worktree you name; caches may be lost or become older |
| `git cow stats` | Show the size of each worktree and how much of it is shared |
| `git cow doctor` | Check the environment and explain why copy-on-write is not being used |

### Sharing after the fact

`compact` runs at background priority by default and pauses while a worktree is being created. `--fast` uses normal priority, and `--dry-run` only shows how many files it would process and their size.

You can run it while an editor or development server is open. Files that another program has open, even just for reading, are skipped and counted as "in use"; run it again after closing those programs. Directories that cannot be read are skipped and listed, and caches kept on another volume are skipped too; neither counts as an error. On macOS, the files opened by processes of other users and root cannot be listed. While a process started with `sudo` is running, files are skipped and counted as "in use" without any further message, and the next run after that process exits handles them. To share them right away, set the environment variable `COWWT_IGNORE_UNLISTED=1` once you are sure it does not touch the worktree. If a background service running as root (a container, for example) is writing to the worktree, stop it first. Inside a sandbox that does not allow looking at other processes, every file is counted as "in use" in the same way, and a compact that was killed earlier is finished only when you run cowwt again outside the sandbox.

If a program saves a file at the very moment it is processed, both versions are kept and the command exits with code 3. View them with `cowwt recover list` and put them back with `cowwt recover restore <id>`. If the original location already has a file, the kept one is placed next to it and nothing is overwritten.

### Warm baseline

The warm baseline is a hidden directory inside `.git/cowwt` that holds only clean source files and prepared caches. It does not appear in `git worktree list`. When you remove a worktree that has been merged and has newer caches, cowwt hands its caches over to the baseline automatically, and the next worktree benefits right away.

All caches in the baseline come from a single worktree, and updates only make it better: a cache that is still valid is never lost, and dependencies that are not fully installed or do not match the lock files of the default branch never enter it. New worktrees follow the same rule: dependencies that cannot be confirmed are left out for you to install. That includes `node_modules` from bun and Yarn 2 or later, where there is no way to tell whether an install finished. If a worktree lacks one of the caches, or one of its caches is worse, the current baseline is kept. When `baseline refresh` finds no better worktree, only the source files of the baseline catch up with the default branch and the caches stay the same.

If the caches do not get updated, `git cow baseline status` shows what each worktree lacks and which of its caches are older or do not match the lock files. If the project no longer uses a cache, or you want to switch to a particular worktree, use `baseline refresh --from <path>` or `baseline clear`.

## Configuration

No configuration is required. To adjust something, put `.cowwt.toml` in the repository root (it can be committed and shared), personal overrides in `.cowwt.local.toml`, and global defaults in `~/.cowwt/config.toml`. See [docs/cowwt.example.toml](docs/cowwt.example.toml) for a complete example.

```toml
mode = "warm"            # "strict": check out tracked files only

[copy_ignored]
include = ["node_modules", "target", ".venv", ".next", ".env", ".env.local"]
```

Content is brought along only if it matches `include` and is actually ignored by git. A `.worktreeinclude` file in the repository (`.gitignore` syntax) works too and is added to `include`.

`.env` and `.env.local` are brought along by default, taken from the main worktree. Set `local_from = "current"` to take them from the worktree you run the command in. If you do not want secrets in every worktree, remove them from `include`.

| Environment variable | Effect |
| --- | --- |
| `COWWT_BYPASS=1` | Bypass cowwt completely |
| `COWWT_VERBOSE=1` | Print detailed progress |
| `COWWT_QUIET=1` | Print no messages |
| `COWWT_LANG` | Set to `zh` or `en` to choose the language of messages (0.1.1 or later) |
| `COWWT_REAL_GIT` | Path to the real git |
| `COWWT_HOME` | Path to the data directory |

All messages go to stderr and, by default, appear only in interactive terminals, so they do not disturb scripts that parse git output.

## Platform support

Availability is decided by an actual test, not by the file system's name.

| Platform | Copy-on-write | When unavailable |
| --- | --- | --- |
| macOS, APFS | `clonefile`, a whole directory in one call | Normal checkout; only small files such as `.env` are copied |
| Linux, Btrfs / XFS (reflink) / bcachefs | `FICLONE`, mtime preserved | Same as above, or share the baseline caches with `fuse-overlayfs` |
| Windows, ReFS / Dev Drive | Block cloning | On NTFS, also a normal checkout with only small files copied |

- The worktree and the repository must be on the same volume to share data.
- On Linux with ext4, you can set `fallback = "overlay"` and run `cowwt baseline refresh` once first. The overlay is used only for cache directories; after a reboot, restore it with `cowwt overlay remount`.
- On Windows, run `cowwt doctor --setup-devdrive` for the steps to create a Dev Drive.
- With sparse checkout, or when line-ending settings are overridden on the command line, git checks out the source files normally and the caches are still brought along.

## Uninstalling

```bash
cowwt uninstall
```

This removes the shim, the marked blocks in your startup files, the global git configuration entries, the hooks and the warm baselines. Any other changes you made to those files after installation are kept, and no worktree is affected. If a cowwt operation is running in a repository, that repository is not cleaned up and the command exits with 1; run it again once the operation has finished. Then remove the program itself the same way you installed it, for example with `npm uninstall -g cowwt`.

Run `cowwt uninstall` before deleting the program. Doing it in the other order does not break git, because a dead shim is skipped. If you had enabled `--claude-hook`, however, you need to remove it from the Claude Code settings by hand.

## Development

The toolchain is pinned in `mise.toml`:

```bash
mise install
```

```bash
cargo test --workspace --features cowwt-cli/checkpoints
```

The `checkpoints` feature enables the pause points that the concurrency, crash and sequence tests need. Without it, those test files are not compiled. The sequence tests (`--test model`) take a few minutes; on failure they print the shortest failing sequence, which you can replay by setting `COWWT_MODEL_REPLAY`.

Set `COWWT_TEST_DIR` to run the integration tests on a particular volume, such as Btrfs or a Dev Drive. For the design, see [docs/architecture.en.md](docs/architecture.en.md). For releases, see [docs/releasing.en.md](docs/releasing.en.md).

## License

[PolyForm Noncommercial License 1.0.0](LICENSE). The source is publicly available and may be used, modified and distributed for noncommercial purposes. Commercial use is not permitted.
