# Architecture

[简体中文](architecture.md) | **English**

## Core principle

Copy-on-write is only an accelerator; git always has the final say on correctness. cowwt never decides for itself what a new worktree should contain. It only puts files that are very likely correct in place ahead of time, then has git verify them.

## Creation flow

```text
git worktree add <args>
  │  Parse arguments: anything unrecognized is passed to git unchanged
  ▼
git worktree add --no-checkout <args>      git handles branches, validation and errors
  ▼
Pick a source: same volume, most complete caches, smallest diff to the target commit
  ▼
Clone source files: only files known to be clean, recorded in the index with new stat data
  ▼
git reset --hard                            Fill in the differences; output matches plain git
  ▼
Bring caches: allowlist ∩ content the target worktree really ignores → relocate absolute paths
  ▼
post-checkout hook                          Arguments, environment and exit code match plain git
```

If cloning the source files fails, the directory is emptied and `git reset --hard` checks everything out from scratch. If the checkout fails or an interrupt signal arrives, the worktree is unregistered and the branch is restored.

## Invariants

1. **Source equivalence**. A file is considered clean only if its size, mtime, ctime, inode and type all match the source index and its mtime is earlier than the time the index was written. If any `.gitattributes` differs, git checks out the whole corresponding subtree.
2. **Single source**. Source files and caches come from the same directory. Build tools rely on mtime to tell what is up to date, so mixing sources would make stale artifacts look valid.
3. **Same-volume operations**. All temporary files are created next to the target directory, never in the system temporary directory.
4. **Index takeover**. Supports v2, v3 and v4, with SHA-1 and SHA-256. Split indexes and sparse directory indexes are first converted by git on a temporary copy; the source's index is not modified.
5. **Path relocation**. Absolute paths in caches are changed to the new worktree. A cache that cannot be relocated is discarded entirely, because it could end up modifying the source directory.
6. **Concurrency safety**. Baselines are built in generations and switched atomically. Readers hold a shared lock and writers hold an exclusive lock. Registering a worktree is locked too: git itself takes no lock there, so when several worktrees are created at once, one process can fail on a registration another has only half written. Creations handed over to git unchanged also hold the lock while registering and release it right after. A removal first waits for registrations in progress, but holds no lock while deleting. The wait is capped at 10 seconds, after which cowwt proceeds the way plain git would.
7. **Clean output**. stdout matches plain git; messages go only to stderr.

## Three layers of integration

| Layer | Covers | Result |
| --- | --- | --- |
| `git` shim | Every tool that calls git through `PATH` | Copy-on-write for both source files and caches |
| Config-based `post-checkout` hook | Tools that call git by a fixed path | Normal checkout for source files, copy-on-write for caches |
| `cowwt compact` | Clients that do not run hooks, and worktrees created earlier | Sharing after the fact |

The shim and `cowwt` are the same program, which tells its roles apart by the name it was called with. On Unix the shim is a symbolic link: it follows program upgrades automatically, and if the program is deleted, the shell skips the dead link and finds the real git.

With an npm install, the program lives in `node_modules` and disappears when you switch Node versions. `setup` therefore keeps an independent copy at `~/.cowwt/bin/git-cow`, points the shim at it, and records where it came from in `~/.cowwt/npm.json`. Each time cowwt handles `git worktree` or you run `cowwt`, it compares versions. After an upgrade, it first checks that the new program runs and then replaces the copy atomically. Other git commands skip this check.

The shim recognizes only `worktree add / remove / prune` written directly on the command line. Commands triggered through a git alias are expanded inside the git process and are covered by the second layer.

## Cache relocation

| Cache | Handling |
| --- | --- |
| Python virtual environments | Shebangs, activation scripts, `.pth`, `direct_url.json`, `RECORD`, Windows launchers |
| Cargo `target` | Rewrites dep-info. For units that baked in the source worktree's path at compile time (for example through `env!("CARGO_MANIFEST_DIR")`), the fingerprint is deleted to trigger a rebuild; all other units stay fresh |
| `node_modules` | `.bin` scripts and package manager state files |
| Any cache | Absolute symbolic links and Windows junctions pointing to the source worktree |

Rewritten files keep their original mtime. A `target` that is being built (cargo holds its lock) is not brought along.

To support another ecosystem, implement `Relocator` and register it in `RELOCATORS`.

## Code layout

```text
crates/
├── cowwt-git-shim/    No dependencies: argument scanning, locating the real git, exec
├── cowwt-core/
│   ├── fs/            Clone engines for three platforms, stat, directory trees, overlay mounts, physical block queries
│   ├── git/           Command wrapper, argument parsing, index, source selection, source cloning, hooks, baseline
│   ├── relocate/      Relocation rules for each kind of cache
│   ├── ops/           add, remove, fill, baseline, compact, stats
│   ├── pattern.rs     Cache path matching
│   ├── config.rs      Configuration merging
│   ├── lock.rs        Cross-process file locks
│   └── interrupt.rs   Signal handling
└── cowwt-cli/         Command line, setup / uninstall, doctor, tool hook protocols
```

## What it deliberately does not do

- **No hard links on NTFS**: several worktrees would share one file, and a write in any of them would corrupt the others.
- **No overlay mounts for source files**: mounts disappear after a reboot, and the source files would look as if they had all been deleted. Overlays are used only for caches that can be regenerated.
- **No Windows Projected File System**: it needs an administrator to enable a system component and a permanent background process, which contradicts the goal of being unnoticeable.
- **No takeover of `core.hooksPath`**: it would disable all of the repository's own hooks and make some hook managers refuse to work.
