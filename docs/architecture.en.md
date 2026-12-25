# Architecture

[简体中文](architecture.md) | **English**

## Core principle

Copy-on-write is only an accelerator; git always has the final say on correctness. cowwt never decides for itself what a new worktree should contain. It only puts files it has checked in place ahead of time and leaves the rest to git.

Every write follows four rules:

1. **Evidence before trust**. Content is recorded in the git index only after it has been checked. A file's times and size can show that nothing changed since the check, not that the content is right.
2. **Prepare in private, install without overwriting**. Content is finished in a staging area, then moved in with a rename that fails if the target exists. On failure, only the staging area is discarded.
3. **Move out of the path, then judge, then delete**. Anything that cannot be shown to be safe to delete is put back or kept.
4. **Pay only for what is needed**. Unchanged content is not read again, and background work gives way to foreground work.

## Creation flow

```text
git worktree add <args>
  │  Parse arguments: anything unrecognized is passed to git unchanged
  ▼
git worktree add --no-checkout <args>      git handles branches, validation and errors
  ▼
Pick a source: same volume, most complete caches, smallest diff to the target commit
  ▼
Check: find the source files whose content equals the target commit
  ▼
Clone into a staging area next to the target, then confirm the source has not changed
  ▼
Install without overwriting; write index entries only for confirmed files
  ▼
git reset --hard                            Fill in the differences; output matches plain git
  ▼
Bring caches: allowlist ∩ content the target worktree really ignores
              → relocate absolute paths in the staging area → install without overwriting
  ▼
post-checkout hook                          Arguments, environment and exit code match plain git
```

If cloning the source files fails, only the staging area is discarded and `git reset --hard` checks everything out from scratch.

If the checkout fails or an interrupt signal arrives, the directory is first moved to the staging area and searched for files that other programs put there. If there are none, it is deleted and the worktree is unregistered; otherwise it is put back and the files are listed. The branch is restored only if it still points to the commit this run wrote.

If the process is killed, its journal stays in `.git/cowwt/journal`. The next worktree command finishes the cleanup from it.

## Sharing after the fact

`compact` makes existing worktrees share identical content. The three platforms offer different primitives, so the method differs:

| Platform | Method |
| --- | --- |
| Linux | `FIDEDUPERANGE`: the kernel locks both files, compares them and shares in place |
| Windows ReFS | Opens the target exclusively, compares, then shares in place with block cloning; skips files other programs have open |
| macOS | Prepares a replacement in the staging area and swaps it with the original, then checks who still has the old file open; swaps back if it is in use or has changed |

Files whose owner cannot be determined go to `.git/cowwt/recovered`. Use `cowwt recover` to view them or put them back; cowwt never deletes them on its own.

## Invariants

1. **Source equivalence**. The first time each state of a file is used, its content is read and checked against the git object. The result is stored in `.git/cowwt/evidence` by path, object and file identity. The identity covers device, inode, size, permissions, mtime and ctime; if any of them changes, the file is checked again, and it must be exactly the same before and after cloning. Everything is checked again when settings that affect checkout change, such as line endings or filters. If any `.gitattributes` differs, git checks out the whole corresponding subtree.
2. **Single source**. Source files and cache directories come from the same worktree. Build tools rely on mtime to tell what is up to date, so mixing sources would make stale artifacts look valid. Single files such as `.env` describe an environment rather than a build, so they always come from the main worktree; `local_from` changes this.
3. **Same-volume operations**. Temporary files are created next to the target directory or inside `.git/cowwt`, never in the system temporary directory.
4. **Index takeover**. Supports v2, v3 and v4, with SHA-1 and SHA-256. Split indexes and sparse directory indexes are first converted by git on a temporary copy; the source's index is not modified.
5. **Path relocation**. Absolute paths in caches are changed to the new worktree. A cache that cannot be relocated is discarded entirely, because it could end up modifying the source directory.
6. **Concurrency safety**. Baselines are built in generations and switched atomically. Readers hold a shared lock and writers hold an exclusive lock. Registering a worktree is locked too: git itself takes no lock there, so when several worktrees are created at once, one process can fail on a registration another has only half written. Creations handed over to git unchanged also hold the lock while registering and release it right after. A removal first waits for registrations in progress, but holds no lock while deleting. The wait is capped at 10 seconds, after which cowwt proceeds the way plain git would.
7. **Clean output**. stdout matches plain git; messages go only to stderr.
8. **Restrained resource use**. All cowwt processes together use at most half of the cores for worker threads. `compact` and baseline refreshes run at background priority, only one `compact` runs per volume, and it pauses while a worktree is being created.

## Guarantees and limits

| Operation | Guarantee | Limit |
| --- | --- | --- |
| Creating a worktree | Changes made to the source by writing, truncating or renaming during creation never enter the new worktree marked as clean | Writes through a memory map do not update timestamps, and git cannot see them either; use `cowwt add --verify` or `verify = "content"` to cover them |
| `compact`, Linux | No write can happen between comparing and sharing | None |
| `compact`, Windows | No other program has the target open while it is processed | Programs with an existing memory map are not kept out; since the operation is in place, their writes do not go to a different file |
| `compact`, macOS | Writes by the current user's programs are not lost, and both versions are kept on conflict | Processes of other users and root are not visible, so do not run it while they keep writing; between the swap and the swap back, the path briefly shows the original content |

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
│   ├── fs/            Clone engines for three platforms, file identity, bulk scanning, non-overwriting rename, metadata, overlay mounts
│   ├── evidence/      Content checks and their records
│   ├── txn/           Staging, installing, moving out, journal, kept files, conditional branch updates
│   ├── share/         Sharing after the fact on three platforms
│   ├── sched/         Concurrency, priority, cross-process quota
│   ├── git/           Command wrapper, argument parsing, index, source selection, source cloning, hooks, baseline
│   ├── relocate/      Relocation rules for each kind of cache
│   ├── ops/           add, rollback, remove, fill, baseline, compact, recover, stats
│   ├── pattern.rs     Cache path matching
│   ├── config.rs      Configuration merging
│   ├── lock.rs        Cross-process file locks
│   └── interrupt.rs   Signal handling
└── cowwt-cli/         Command line, setup / uninstall, doctor, tool hook protocols
```

Primitives such as delete and rename may be used only in the low-level modules. Clippy rejects direct calls from `ops/` and `relocate/` (see `crates/cowwt-core/clippy.toml`).

The `checkpoints` feature adds pause points between key steps for the concurrency and crash tests. Release builds do not contain them.

## What it deliberately does not do

- **No hard links on NTFS**: several worktrees would share one file, and a write in any of them would corrupt the others.
- **No overlay mounts for source files**: mounts disappear after a reboot, and the source files would look as if they had all been deleted. Overlays are used only for caches that can be regenerated.
- **No Windows Projected File System**: it needs an administrator to enable a system component and a permanent background process, which contradicts the goal of being unnoticeable.
- **No full check of cloned content by default**: it costs about one extra second of CPU time for 30,000 files, and the identity check already covers everything except memory maps.
- **No automatic check of worktrees created by older versions**: there are no records to judge by, and an automatic repair would overwrite your changes. `cowwt doctor --verify-content` lists, read-only, files that git considers unchanged but whose content differs.
- **No takeover of `core.hooksPath`**: it would disable all of the repository's own hooks and make some hook managers refuse to work.
