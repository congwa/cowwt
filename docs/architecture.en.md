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
Clone into a private directory next to the target, then confirm the source has not changed
  ▼
Run git read-tree in that directory         Fill in the differences without touching any ref
  ▼
Prepare caches: allowlist ∩ content the target worktree really ignores
                → relocate absolute paths in the staging area
  ▼
Confirm the target was not moved, replaced or used
  ▼
Run custom filters, if any,                 Everything can be undone before this point;
one by one in index order                   nothing is rolled back after it
  ▼
Install source files, write the index and install caches, never overwriting
  ▼
post-checkout hook                          Arguments, environment and exit code match plain git
```

If cloning the source files fails, the private directory is emptied and git checks everything out from scratch. If the parent directory is not writable and no private directory can be created, git checks out directly into the target without overwriting files that were there before it started.

**No ref is written after registration.** Someone may already have committed in the new worktree, and `git reset` would move the branch back to the commit creation started from. So the checkout uses `git read-tree` with that commit given explicitly; the branch, `HEAD` and the reflog are written only once, by git, during registration.

**Custom filters run in the target directory and see the same files as in a plain checkout.** A filter can read other files in any way, such as through a wildcard or a script, and its command does not reveal what it depends on. So the files that come before it in the index are installed first, then that one filter runs, and so on; `index.lock` is held meanwhile, as in a plain checkout. The identity of every file installed early is recorded, along with a digest of its content if it was only just written, so a cancelled or failed run can still be undone completely, while files someone has changed are recognized and kept. Standard Git LFS does not depend on its directory and is checked out in the private directory as usual.

**Only the directory this run created is written to.** Others may reuse the path or the name while a worktree is being created. If the target is nested in the main worktree and gets moved away, looking upwards from the old path even finds the main repository. So the target directory is opened right after registration, and a random marker is left in `.git/worktrees/<name>` until creation ends. Before writing the marker, cowwt confirms that this registration points back to the directory: `.git` may just have been changed to point to another worktree. If that cannot be confirmed, no registration is removed. From then on, writes go through the open directory and git commands are given the registration directory explicitly; nothing is looked up by path again. If the directory is moved or replaced, if its `.git` now points to another repository, or if someone has already staged, committed or changed the worktree config in it, writing stops and everything is left in place.

Whether caches and `.env` are ignored is checked right before each item is installed, using the ignore files present in the target at that moment. Anything no longer ignored is not brought along. If another commit has been checked out, nothing more is installed. The commit is checked once more right before post-checkout runs; if it has changed, the hook is not run, so it never receives an outdated commit ID.

During installation, directories with the same name are merged; files with the same name are left as they are and reported. Changes made after installation are never overwritten, and `git status` shows them.

If the checkout fails or an interrupt arrives before installation starts, the target should contain only `.git` and the files installed early for filters, and the registration should have no index. Rolling back relies on that:

| Situation | Action |
| --- | --- |
| The marker does not match: the path now holds someone else's worktree | Touch nothing |
| The directory has any other file, a file installed early was changed, or someone staged, committed, switched branches or changed the worktree config in it | Keep the directory, registration and index, and list the evidence |
| Anything else | Delete the directory and unregister it by its marker |

The branch is kept, as plain git does: someone may have just saved commits on a branch of the same name, and nothing proves that it belongs only to this run. If the target directory already existed, the same empty directory is left behind.

If an interrupt arrives after installation has started, installation finishes and the worktree is kept; the hook is skipped and the exit code is 130.

If the process is killed, its journal stays in `.git/cowwt/journal`. The next worktree command finishes the cleanup from it. If the journal, the staging area or the marker in it cannot be read because of permissions or I/O errors, nothing is cleaned up and no permissions are changed: everything is kept, and the unreadable file is named, until the problem is fixed. Every journal record has a checksum; if the journal is damaged or incomplete, nothing is deleted either, and the locations of the journal and the staging area are reported.

## Sharing after the fact

`compact` makes existing worktrees share identical content. The three platforms offer different primitives, so the method differs:

| Platform | Method |
| --- | --- |
| Linux | `FIDEDUPERANGE`: the kernel locks both files, compares them and shares in place |
| Windows ReFS | Opens the target exclusively, compares, then shares in place with block cloning; skips files other programs have open |
| macOS | Prepares a replacement in the staging area and swaps it with the original, then checks who still has the old file open; swaps back if it is in use or has changed |

Files whose owner cannot be determined go to `.git/cowwt/recovered`. Use `cowwt recover` to view them or put them back; cowwt never deletes them on its own. If a directory in there cannot be read, or the original location is unknown, putting files back moves nothing; fix the problem and try again. Links are not followed when files are put back, so they always stay inside the original worktree. If a directory above the worktree has been replaced by a link, nothing is put back and the files stay where they are.

On macOS, the git index must be updated for files that were swapped. Before that, the new content is checked once more, and cowwt waits until the second of its last change has passed: common builds of git compare times by the second, so updating too early would hide edits made within that second.

## Mutual exclusion

Operations that change worktrees or cowwt state hold `.git/cowwt.lock` in shared mode; `cowwt uninstall` holds it exclusively while it cleans a repository. During an operation, the staging area may hold the only copy of a file. So if an operation is running, or one could not be finished, `uninstall` leaves that repository alone, explains why and exits with 1.

## Invariants

1. **Source equivalence**. The first time each state of a file is used, its content is read and checked against the git object. The result is stored in `.git/cowwt/evidence` by path, object and file identity. The identity covers device, inode, size, permissions, mtime and ctime; if any of them changes, the file is checked again, and it must be exactly the same before and after cloning. Everything is checked again when settings that affect checkout change, such as line endings or filters. If any `.gitattributes` differs between the source's index (including staged but uncommitted changes) and the target commit, git checks out the whole corresponding subtree. When `core.symlinks` is off, git checks out symbolic links as well.
2. **Single source**. Source files and cache directories come from the same worktree. Build tools rely on mtime to tell what is up to date, so mixing sources would make stale artifacts look valid. Single files such as `.env` describe an environment rather than a build, so they come from the main worktree by default; `local_from` changes this. Inside a hook the current directory is already the new worktree, so cowwt walks up the parent processes to find where git was run. Windows does not offer this; cowwt says so and uses the main worktree.
3. **Same-volume operations**. Temporary files are created next to the target directory or inside `.git/cowwt`, never in the system temporary directory.
4. **Index takeover**. Supports v2, v3 and v4, with SHA-1 and SHA-256. Split indexes and sparse directory indexes are first converted by git on a temporary copy; the source's index is not modified.
5. **Path relocation**. Absolute paths in caches are changed to the new worktree. A cache that cannot be relocated is discarded entirely, because it could end up modifying the source directory.
6. **Concurrency safety**. Baselines are built in generations and switched atomically. Readers hold a shared lock and writers hold an exclusive lock. The automatic hand-over while removing a worktree does not queue behind another rebuild: it is skipped when another command is rebuilding the baseline. When the lock is only held by readers it waits for them (3 seconds at most) and then checks once more that the hand-over is still worth doing. `remove --warm` and `baseline refresh` still wait. If a cache that the source has could not be brought into the new generation and the current baseline has it, the switch does not happen and the current baseline is kept. Caches the source does not have but the current baseline does are carried into the new generation, and the modification times of source files are adjusted to match (changed files get the current time, unchanged ones are never older than in the previous generation), so build tools that compare modification times do not take the older output for up to date. A removal hands the caches over first; the worktree is still intact meanwhile, so other commands can keep cloning from it. It then creates a removal marker under `.git/cowwt/leaving/` and waits for commands that are reading the worktree (3 seconds at most) before git deletes it. Source selection avoids marked worktrees and leaves a reading note while it clones; when a removal is killed the marker stays, and that worktree is no longer used as a source until it is removed again. Registering a worktree is locked too: git itself takes no lock there, so when several worktrees are created at once, one process can fail on a registration another has only half written. Creations handed over to git unchanged also hold the lock while registering and release it right after. A removal first waits for registrations in progress, but holds no lock while deleting. The wait is capped at 10 seconds, after which cowwt proceeds the way plain git would.
7. **Clean output**. stdout matches plain git; messages go only to stderr.
8. **Restrained resource use**. All cowwt processes together use at most half of the cores for worker threads. `compact` and `baseline refresh` run at background priority (the hand-over while removing a worktree runs at normal priority, because the user is waiting for that command), only one `compact` runs per volume, and it pauses while a worktree is being created.

## Guarantees and limits

| Operation | Guarantee | Limit |
| --- | --- | --- |
| Creating a worktree | Changes made to the source by writing, truncating or renaming during creation never enter the new worktree marked as clean | On macOS, source files that a program of the current user has mapped writable are not trusted and are checked out by git. On other platforms, and for processes of other users and root, writes through a memory map do not update timestamps and git cannot see them either; use `cowwt add --verify` or `verify = "content"` to cover them. Within one second of creation, an edit that keeps the size and restores the mtime is invisible to a git that compares times by the second. When git checks out directly, files that appear at the same paths during the checkout are overwritten, as with plain git |
| `compact`, Linux | No write can happen between comparing and sharing | None |
| `compact`, Windows | No other program has the target open while it is processed | Programs with an existing memory map are not kept out; since the operation is in place, their writes do not go to a different file |
| `compact`, macOS | Files that the current user's programs have open or mapped (even read-only; watchers that only receive change events excepted) are never replaced, so writes are not lost; when a file is opened and written only after the check, both versions are kept | The files opened by processes of other users and root cannot be listed. While a process started with `sudo` is running (it has a terminal, or one of its ancestors belongs to the current user), everything is skipped (set `COWWT_IGNORE_UNLISTED=1` once you are sure they do not touch the worktree); while another logged-in user has processes, files that others can write to are skipped (judged by permission bits, owner and ACL). Skipped files are only counted as "in use", with no further message, and are handled by a later run. Root background processes that detached from the terminal cannot be told apart, so do not run it while they keep writing; inside a sandbox that does not allow looking at other processes everything is skipped, and a compact that was killed is finished only outside it; for a file opened only after the check, the path briefly holds a replacement with the same content between the swap and the swap back |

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
│   ├── txn/           Staging, installing, moving out, journal, kept files, ownership of registrations, exclusion with uninstall
│   ├── share/         Sharing after the fact on three platforms
│   ├── sched/         Concurrency, priority, cross-process quota
│   ├── git/           Command wrapper, argument parsing, index, source selection, source cloning, filters, hooks, baseline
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
