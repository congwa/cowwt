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
Prepare caches: allowlist ∩ content the target worktree really ignores
                → relocate absolute paths in the staging area
  ▼
Once all are ready, install them together   From here on the worktree is complete
without overwriting                         and is no longer rolled back
  ▼
post-checkout hook                          Arguments, environment and exit code match plain git
```

If cloning the source files fails, only the staging area is discarded and `git reset --hard` checks everything out from scratch.

When the worktree is registered, a random marker is left in `.git/worktrees/<name>`; it is removed once creation succeeds. Others may reuse the path or the name, so rolling back trusts only this marker.

If the checkout fails or an interrupt signal arrives, the directory is moved to the staging area, the marker is checked, and then each file is judged:

| Situation | Action |
| --- | --- |
| The marker does not match: someone else has created a worktree at this path | Put it back and touch nothing |
| Content that this run did not write, or files edited after the checkout finished | Put it back, keep the registration and list the files |
| The checkout stopped halfway and a file is empty or has only its first part | It may be unfinished or edited: move it to the kept files, clean up the rest |
| Anything else | Delete it and unregister it by its marker |

The branch is restored only if it still points to the commit this run wrote. If the target directory already existed, the same empty directory is left behind.

The worktree is complete when caches start to be installed. An interrupt after that point does not roll back: the worktree is kept, the hook is skipped and the exit code is 130.

If the process is killed, its journal stays in `.git/cowwt/journal`. The next worktree command finishes the cleanup from it.

## Sharing after the fact

`compact` makes existing worktrees share identical content. The three platforms offer different primitives, so the method differs:

| Platform | Method |
| --- | --- |
| Linux | `FIDEDUPERANGE`: the kernel locks both files, compares them and shares in place |
| Windows ReFS | Opens the target exclusively, compares, then shares in place with block cloning; skips files other programs have open |
| macOS | Prepares a replacement in the staging area and swaps it with the original, then checks who still has the old file open; swaps back if it is in use or has changed |

Files whose owner cannot be determined go to `.git/cowwt/recovered`. Use `cowwt recover` to view them or put them back; cowwt never deletes them on its own. If a directory in there cannot be read, putting files back moves nothing; fix the permissions and try again.

On macOS, the git index must be updated for files that were swapped. Before that, the new content is checked once more, and cowwt waits until the second of its last change has passed: common builds of git compare times by the second, so updating too early would hide edits made within that second.

## Mutual exclusion

Operations that change worktrees or cowwt state hold `.git/cowwt.lock` in shared mode; `cowwt uninstall` holds it exclusively while it cleans a repository. During an operation, the staging area may hold the only copy of a file. So if an operation is running, or one could not be finished, `uninstall` leaves that repository alone, explains why and exits with 1.

## Invariants

1. **Source equivalence**. The first time each state of a file is used, its content is read and checked against the git object. The result is stored in `.git/cowwt/evidence` by path, object and file identity. The identity covers device, inode, size, permissions, mtime and ctime; if any of them changes, the file is checked again, and it must be exactly the same before and after cloning. Everything is checked again when settings that affect checkout change, such as line endings or filters. If any `.gitattributes` differs between the source's index (including staged but uncommitted changes) and the target commit, git checks out the whole corresponding subtree. When `core.symlinks` is off, git checks out symbolic links as well.
2. **Single source**. Source files and cache directories come from the same worktree. Build tools rely on mtime to tell what is up to date, so mixing sources would make stale artifacts look valid. Single files such as `.env` describe an environment rather than a build, so they come from the main worktree by default; `local_from` changes this. Inside a hook the current directory is already the new worktree, so cowwt walks up the parent processes to find where git was run. Windows does not offer this; cowwt says so and uses the main worktree.
3. **Same-volume operations**. Temporary files are created next to the target directory or inside `.git/cowwt`, never in the system temporary directory.
4. **Index takeover**. Supports v2, v3 and v4, with SHA-1 and SHA-256. Split indexes and sparse directory indexes are first converted by git on a temporary copy; the source's index is not modified.
5. **Path relocation**. Absolute paths in caches are changed to the new worktree. A cache that cannot be relocated is discarded entirely, because it could end up modifying the source directory.
6. **Concurrency safety**. Baselines are built in generations and switched atomically. Readers hold a shared lock and writers hold an exclusive lock. Registering a worktree is locked too: git itself takes no lock there, so when several worktrees are created at once, one process can fail on a registration another has only half written. Creations handed over to git unchanged also hold the lock while registering and release it right after. A removal first waits for registrations in progress, but holds no lock while deleting. The wait is capped at 10 seconds, after which cowwt proceeds the way plain git would.
7. **Clean output**. stdout matches plain git; messages go only to stderr.
8. **Restrained resource use**. All cowwt processes together use at most half of the cores for worker threads. `compact` and baseline refreshes run at background priority, only one `compact` runs per volume, and it pauses while a worktree is being created.

## Guarantees and limits

| Operation | Guarantee | Limit |
| --- | --- | --- |
| Creating a worktree | Changes made to the source by writing, truncating or renaming during creation never enter the new worktree marked as clean | Writes through a memory map do not update timestamps, and git cannot see them either; use `cowwt add --verify` or `verify = "content"` to cover them. Within one second of creation, an edit that keeps the size and restores the mtime is invisible to a git that compares times by the second |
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
│   ├── txn/           Staging, installing, moving out, journal, kept files, ownership of registrations, conditional branch updates, exclusion with uninstall
│   ├── share/         Sharing after the fact on three platforms
│   ├── sched/         Concurrency, priority, cross-process quota
│   ├── git/           Command wrapper, argument parsing, index, source selection, source cloning, hooks, baseline
│   ├── relocate/      Relocation rules for each kind of cache
│   ├── ops/           add, rollback, remove, fill, baseline, compact, recover, stats
│   ├── pattern.rs     Cache path matching
│   ├── config.rs      Configuration merging
│   ├── lock.rs        Cross-process file locks
│   ├── origin.rs      Finds the directory of the git command that triggered a hook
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
