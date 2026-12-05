# Local library and recovery contract

## Layout and identity

New Linux libraries use `~/.appdepot`. A marked older XDG library remains selected until an explicit migration; distinct marked libraries at both default locations require explicit root selection. Windows uses AppData and macOS uses Application Support. Metadata and content roots may still be configured separately. The combined Linux layout is:

```text
library.sqlite       local profiles, snapshots, jobs and verified locations
desktop-preferences.json  non-secret desktop preferences
apps/<local-id>/    independent writable portable runtime copies
objects/             immutable verified file bytes, keyed by digest
artifacts/           completed user-visible file/tree materializations
staging/<job-id>/    partial bytes, inventory snapshot and resume journal
userdata/<local-id>/ App Depot-managed application data
artwork/             bounded, validated display cache
```

Paths are illustrative local implementation details, not Server protocol fields. Persist `ServerProfileId`, normalized connection URL, display name, capability snapshot, token reference, App/Release/Association IDs, Artifact identity, declaration raw JSON and revision/ETag, optional channel snapshot, artwork metadata, download jobs, completion manifests and timestamps. Store content length and digests as exact 64-bit integers/hex; no JSON floating-point conversion. One profile may be offline, deleted remotely or inaccessible while its completed local copies remain available. Show cached metadata with last-sync time and stale status. Do not claim a local copy is still authorized by the Server.

The desktop app reuses this database and the same validated metadata/content roots as the CLI. Its separate `desktop-preferences.json` beside the database stores only theme, grid/list preference and last selected profile ID; it contains no credentials. The file is bounded, owner-only on Unix and replaced atomically; unsafe symlinks are rejected. The app keeps decoded artwork textures in memory only for the current session, keyed by profile, App, role and Server binding; a completed catalog sync invalidates them. Restarted offline browsing retains cached catalog metadata and verified Artifact paths but uses artwork placeholders until the Server is reachable again. Starting a download may refresh individual metadata records; this does not advance the last complete catalog synchronization marker.

### Implemented M1.2 foundation

`LibraryPaths` uses `~/.appdepot` for a new Linux library and keeps a previously marked XDG default active until explicit migration; AppData and Application Support remain the Windows/macOS defaults. CLI flags/environment can select the metadata root and content root independently. The metadata root contains `library.sqlite`; the content root contains prepared `objects/`, `artifacts/`, `staging/`, `artwork/`, `apps/`, and `userdata/` directories. Both roots carry the same `.app-depot-library-id` UUID marker so a data root cannot silently be paired with another content root. On Unix, newly created directories are private and the database is mode `0600`; existing roots/databases with group or other access are refused rather than silently changed. Root paths must be absolute and contain no symlink components or `.`/`..`. Initialization creates only its named entries and refuses unknown existing SQLite schemas. Windows/macOS filesystem validation still needs platform testing.

Schema version 1 stores profiles, App/Release/association/Artifact metadata JSON, and Release declaration snapshots with scope revision IDs and snapshot ETags. JSON uses exact integer parsing and preserves unknown properties. The schema reserves minimal `verified_content` and `download_jobs` identity/state tables; M1.2 does not write them or mark any content verified. Timestamps are Unix milliseconds. Every successful sync writes fetched metadata and the profile's capabilities/status/timestamp in one SQLite transaction. A failed fetch leaves the prior catalog and last successful sync intact. Cached rows retain their last-seen time; `stale` means absent from the latest completed sync, while `source: cache` always distinguishes them from a live API response. Successful synchronization never deletes unseen rows, since remote publication and access can change. A Release snapshot is internally consistent, but the Server does not expose a globally atomic catalog snapshot.

Changing an origin creates a new profile ID and archives the old profile/cache. Explicit profile removal also archives and retains its metadata for offline browsing, while removing its secure-store token. Archived profiles cannot synchronize. The CLI offers no purge in M1.2. Desktop and CLI use native secure storage for persistence. Decky also supports the SteamOS device-session fallback documented in STEAMOS_DECKY.md. A profile with a saved credential reports an error if Secret Service, Credential Manager or Keychain cannot return it. Guest access requires an anonymous profile. The CLI also supports a temporary process credential via `APP_DEPOT_TOKEN`. Native storage was validated on the Linux development host; Windows/macOS backends remain untested.

### Implemented M1.3 File Artifact transfer

Schema version 2 migrates version 1 in one SQLite transaction without discarding profiles or cached declarations. It records File jobs with association identity, expected size, strong response ETag, accepted byte count, SHA-256 checkpoint, attempts, timestamps and last error. Job locks prevent two local processes from transferring the same job; the SQLite active-job index prevents duplicate active jobs for one profile/association. `Queued`, `Downloading`, `Verifying`, `Committing`, `Completed`, `Paused`, `Failed` and `Cancelled` are durable states. Cancellation retains staging. On Windows, explicitly removing a failed or cancelled download deletes its journal rows and recognized private staging entries. Missing staging is accepted. Unrecognized entries stop removal with a path diagnostic. The operation preserves CAS objects and published artifacts. Repeated acquisition reuses an active task or a failed task matching the profile, association and artifact. A CLI invocation reconciles interrupted active states and verifies any interrupted commit before marking it complete.

Staging uses `staging/<job-id>/file.part`. File bytes and the parent directory are synchronized before SQLite records a checkpoint. On resume, the staged prefix is rehashed against the stored checkpoint; an unrecorded tail is truncated and a corrupt prefix restarts from zero. A strong ETag is required. The client validates exact `Content-Length`, `Content-Range`, offset and total for `206`; a full `200` restarts the file, and a valid `416` resets and retries within the bounded retry policy. Transport failures and HTTP 429/502/503/504 receive at most three short retries; digest mismatch and authorization errors do not. The content root's available space is checked before transfer. Only regular files are accepted; on Unix file opens refuse final-component symlinks.

Verified bytes are linked without whole-file copying into `objects/<digest-prefix>/<digest>` and `artifacts/<profile-id>/<association-id>/<digest>` on the same content filesystem. The linked inode is made read-only before completion; existing objects and materializations are rehashed before reuse. The content-root and SQLite database may be on separate filesystems; the file hierarchy is synchronized before the SQLite completion transaction. A crash in `Committing` is reconciled by re-verifying staged or promoted bytes. `download files` rehashes completed materializations before reporting them offline. A local user who deliberately changes permissions can still modify their own bytes; subsequent reads detect a digest mismatch. No filename, executable permission, installation or launch behavior is inferred from the bytes. Linux durability has been exercised; Windows/macOS directory-sync behavior needs platform validation.

### Implemented M1.4 Tree Artifact transfer

Schema version 3 migrates version 1 or 2 transactionally, retaining File jobs and verified content. A Tree job stores the complete inventory JSON and strong inventory ETag after validating every page, canonical order, Tree Identity v1 and destination names. `tree_files` stores file ID, original path, size, digest, executable flag, checkpoint, transfer ETag and verified state for each member. An interrupted inventory fetch leaves no partial inventory and is retried from the first page. The job's accepted progress is the sum of durable member checkpoints, advanced by checked per-member deltas in one transaction with the member record. Each member stages at `staging/<job-id>/files/<file-id>.part`, resumes through the shared bounded receiver, and promotes to the immutable object store after SHA-256 verification. For a member of at most 64 KiB, the final staging checkpoint can be omitted: its bytes and the object directory are synchronized before the transaction marks the whole member verified. A crash before that transaction can require re-downloading the member. A verified member is rechecked before reuse after restart. Tree members do not create standalone File Artifact associations.

When acquiring or resuming a Tree, an extant member object is checked against
the accepted inventory even if the journal marks that member verified. A size
or SHA-256 mismatch can be repaired using a digest-verified complete member
stage or the individual member endpoint. Before publishing a checked replacement,
the client rechecks and quarantines the conflicting object under
`staging/<job-id>/invalid-<expected-sha256>-<uuid>`. Windows verifies and moves
the same exclusive file handle. Other members keep their bytes and checkpoints.
A failed repair reports the CAS path, expected and observed size and SHA-256.
A matching hash with a conflicting declared size is an inventory inconsistency
and leaves the object intact.

`staging/<job-id>/tree.build` holds the reconstructed tree; `tree.ready` is its synced, verified form. On Unix, member paths are created relative to opened directory handles with no symlink following. Linux uses no-replace directory promotion into `artifacts/<profile-id>/<association-id>/<tree-digest>`. File bytes are copied into the visible tree so its executable flag can differ from other uses of the same immutable object; only the user execute bit is set when declared. A completed tree is rescanned and each member rehashed on offline listing. A crash in `Committing` is reconciled from the ready tree, promoted destination or verified member objects. A failed database completion leaves the job uncompleted for reconciliation. Windows/macOS lack an implemented atomic no-replace Tree promotion and cannot complete Tree jobs yet; their path and directory-sync behavior still needs platform testing.

NativePortableV1 uses the version 4 `installations` table for a locally assigned runtime identity, preparation/removal state and last spawned process identity. A completed profile/Association/Artifact reference and a cached Release declaration snapshot are required. Archived profiles retain these references for offline use. Preparation independently copies verified object bytes into `apps/<local-id>/`; Linux tries FICLONE reflinks and falls back to ordinary copies, never writable hard links. The desktop starts preparation automatically after a compatible download; direct CLI downloads and older verified downloads prepare transparently on first Play. The selected target and declared working directory are opened without following symlinks before direct execution; Play does not hash installed files. User modifications inside the writable installation are permitted and do not alter immutable source identity. `runtime verify` compares installed files with published inventory and reports missing, modified and unexpected paths without changing anything. Confirmed `runtime repair` retains the old installation in `staging/runtime-quarantine-<local-id>` and restores from verified objects, keeping managed user data. A pre-existing repair backup must be inspected before another repair; the client will not overwrite it. App Depot-owned `userdata/<local-id>/` is separate, but native programs without sandboxing may also write outside the library; such external files are never deleted heuristically.

Schema version 9 records the origin Server UUID and verified account UUID when a File or Tree job is created. Guest jobs have no account UUID. Servers predating instance discovery can serve anonymous jobs scoped to the connection profile. Resuming an authenticated transfer checks the recorded UUID pair against the Server before acquiring content. Migration preserves staged data and quarantines unfinished jobs with unknown owners. Completed content and persistent installations keep their original references. Older clients refuse schema 9. Back up the closed library, including SQLite metadata and both marked roots, before migrating if rollback is required. A connection profile identifies an origin. Authorized catalog views are keyed by profile, Server UUID and verified account UUID. Guest uses a separate principal. A complete sync replaces the authorized view. A pre-migration catalog remains inaccessible until synchronized, and ambiguous jobs keep their bytes without inheriting a new account. Favorites and Hidden belong to a Server UUID, account UUID and logical App ID. Sign-out clears the active view and pauses downloads. It preserves installed releases, prefixes and the CAS. Offline account browsing requires the previously bound saved credential. After offline logout, use the Portal to revoke the device if revocation could not be confirmed. For a historical PAT with no recorded Server UUID, independently confirm the instance and use `profile trust PROFILE_ID SERVER_UUID --confirm` before reusing the credential.

File and Tree jobs retain their durable queue rank and checkpoints. New requests append to a library-wide FIFO. An explicit move-to-front changes pending order. Active transfers run to completion unless the user pauses or cancels. On upgrade, existing ranks and staged content retain their order and identity. The additive install request table references the immutable local plan and records its reviewed parameters. The source job and installation generation are linked as execution progresses. The shared Core claim covers the complete installation and prerequisite lifecycle across Desktop, CLI and Decky. A process exit releases the lock. The next worker can recover the same generation and verified bytes. User suspensions and failures require an explicit resume or retry. Requests belonging to archived profiles or a different account remain ineligible. Desktop polls the queue, the Decky backend drains pending work at startup, and CLI `install enqueue PLAN_ID` starts a worker that exits when eligible work is exhausted. `install queue` lists outstanding plans. Queue controls accept the request number. Back up both marked roots with the clients closed before rolling back to an older client.

Desktop reads library items, transfers and installation requests from the selected profile's local snapshot. The local cache records the time of a complete traversal for each Server and principal, including an empty result. A salted digest binds the native-store credential to a verified local profile epoch for presenting cached data. A changed credential requires identity verification. A fresh network response revalidates access before executing a queued install. Refreshing a catalog leaves the current authorized snapshot visible until replacement.

SQLite WAL connections have a five-second busy timeout; schema initialization is serialized, and network/body transfer, hashing and filesystem copy occur outside write transactions. A completed catalog sync marks unseen cached records stale. The connected Browse view hides stale entries, while offline cached browsing and local verified Library entries remain available.

On the CachyOS Btrfs development filesystem, a disposable 16 MiB random-file experiment gave a 16 MiB shared extent after `cp --reflink=always`, while an independently copied and synchronized file had 16 MiB exclusive extent according to `btrfs filesystem du -s`. Reflink creation took about 0.002 s and ordinary copy about 0.004 s in this warm local experiment. These are filesystem measurements, not a whole-game benchmark or a guarantee of zero additional space; the client still validates copies and falls back to independent bytes when FICLONE is unavailable.

## Job state and atomic completion

Durable states: `Queued`, `FetchingInventory`, `Downloading`, `Verifying`, `Committing`, `Completed`, `Paused`, `Failed`, `Cancelled`. Record requested profile, Artifact ID, association context, expected size/digest, file IDs and paths, inventory ETag, per-file validated byte ranges, transfer ETags, attempts, last problem, and final location. Persist state before network work. The desktop displays transient bytes written to staging as received progress and exposes the durable accepted-byte checkpoint in Technical details. Live observations are discarded on restart; only durable checkpoints and verified object records participate in recovery. A live progress bar never proves completion.

For each file, write to a unique staging file with bounded chunks and fsync its data before advancing a durable range checkpoint. On resume, recheck staged length and rehash the whole staged file before trusting completed state; a journal is an optimization, not integrity evidence. Request missing bytes with `Range` and strong `If-Range`; accept 206 only when `Content-Range`, length and validator match the requested segment. If the Server replies 200, discard/restart that staging file from byte zero and verify the full body. Treat 416 by revalidating local length and remote metadata, then restart or fail clearly. No cross-origin credential redirects.

For a tree, fetch all inventory pages without filters, ensure ETag and identity are stable, validate canonical paths and destination representability, check every file hash/size and recompute Tree Identity v1 from the full inventory. Materialize only regular files and explicit directories; set only the portable executable flag where supported. A destination with case or Unicode collisions fails before writing. Do not follow symlinks in destination or staging. The single-file Artifact ID itself gives the expected SHA-256. A completed tree has verified member files and the canonical tree digest.

Commit by preparing a complete verified object/tree under the content root, syncing files and directories, then atomically promoting it without replacing an existing destination on the same filesystem. File Artifacts use no-replace hard links; Tree Artifacts use Linux no-replace directory rename. Update the SQLite record in a transaction after promotion; on crash, recovery reconciles either an orphaned completed path or a job still in `Committing` by re-verifying it. Never mark Completed before the destination exists durably. Do not silently replace an existing completed version. Keep failed staging for bounded retry or explicit cleanup, with disk quota and free-space checks. A paused/failed job does not turn into a verified library item.

## Deletion and limits

Client removal is explicit and local. `runtime remove` removes one writable copy while keeping its verified download and managed data; `runtime remove-complete` or `runtime remove-artifact` also removes that Association's local download, jobs, managed data and unreferenced objects. `runtime remove-app` removes the selected App's writable copies; `runtime remove-app-complete` processes all its cached Associations. The profile, credentials and Server resources remain. A durable `Removing` row resumes deletion after interruption. Linux deletion uses directory handles, no-follow traversal and mount-ID checks; an active tracked process or detected runtime process blocks removal. SQLite references and completed jobs are removed only after owned filesystem entries have been reconciled. Immutable object cleanup checks all verified references, download jobs and Tree member records under a write transaction. Shared objects are retained. Logical usage is available through `library usage`; reflinks, filesystem compression and hard links make exact physical reclaim per item unavailable.

Decky complete uninstall confirms an App and profile snapshot, then revalidates and journals all selected Associations under the lifecycle and download locks before deleting managed data. Transfer queue guards prevent new work for Associations with pending complete removal. Library recovery reuses the same durable installation records. The existing schema version remains readable by prior clients. Complete uninstall includes data and modifications inside App Depot's managed directories. User files outside those directories remain outside the deletion scope.

Each verified File/Tree is inspected independently for offline presentation. A damaged legacy Tree with an extra runtime-created file produces an item-level issue; it does not hide other library entries. Explicit `runtime repair-source` rebuilds a Tree materialization from verified local member objects and preserves the previous directory in `staging/source-quarantine-<job-id>`. A complete removal of that Association also removes its quarantine. The writable runtime can be repaired from immutable objects without network access after its current files are removed with confirmation. No runtime changes are promoted into immutable objects.

`library migrate DESTINATION_ROOT --confirm` copies a selected marked library, including separate metadata/content roots, into a new single root. The source remains intact. Current client instances hold a shared library access lock; migration takes it exclusively and refuses an open source library. SQLite is copied through `VACUUM INTO`, not by moving an open database; copied files are rechecked, and a temporary destination is promoted without replacement after opening it successfully. Unknown regular files inside an old materialization are preserved but do not become trusted. A failed or interrupted migration leaves the old root usable and may leave a `.appdepot-migrating-<UUID>` staging directory for manual inspection; it never auto-deletes the source. Close other client instances and pause active transfers before migration. Older client versions do not honor the new access lock. Cleanup of an old source root is deliberately not automated because unrelated files and post-migration changes cannot yet be proven absent. Tokens remain in native secure storage and are not copied into the library.

Schema version 6 adds the profile-scoped `installation_plans` table in one
transaction. It stores a local UUID, the resolved JSON (including the exact
Release revision, platform, normalized selections and source references), and a
SHA-256 fingerprint of the locally serialized JSON. This fingerprint is not a
Server identity. No installation state or verified content is changed by saving
a plan. Clients limited to schema 5 reject the newer library; use a pre-upgrade
backup if returning to an older client. The reader never executes plan metadata.

### Standard installation materialization boundary

The shared `materialization::destination_layout(&Plan)` projects a previously
validated Standard plan to destination `InventoryEntry` values. These are not
a Tree Identity inventory: source file IDs and digests can repeat. Paths are
relative to the payload root, with explicit parent and empty directories.
Core authorizes each source against its completed Artifact reference before
calling the filesystem adapter. The adapter independently checks size and
SHA-256 and copies writable independent files, preserving portable executable
attributes on Linux. The adapter publishes a generation UUID directory under
`apps/` without replacement, with a `payload/` directory and a sibling
`.app-depot-installation-id` marker containing the UUID. Publication does not
activate a generation; only the Core SQLite transaction does. Verification
checks the marker and exact destination layout without mutation. The shared
Core calls `publish_generation(content, id, entries, object)` and
`verify_generation(root, id, entries)` in `materialization`. Windows uses
`windows_fs::publish_tree_install(to, id, entries, object)` and
`windows_fs::verify_tree_install(to, id, entries)`; the object callback maps a
SHA-256 digest to an already authorized CAS path. No adapter may execute
prerequisites or infer launch semantics.

Schema version 7 adds `release_installations`, `installation_generations` and
`installation_sources` in an additive transaction. The stable local installation
identity is keyed by profile and Release, and each new generation references
one saved plan ID. Legacy `installations`, verified downloads, jobs, saved
plans and credentials remain unchanged. Schema version 8 additionally journals
prerequisite consent rounds and outcomes. Older clients refuse schema 8; use a
pre-upgrade backup to return to an older executable.

An explicit Standard install journals a `Preparing` generation and all final
payload source Association/Artifact pairs before acquisition. Existing completed
jobs and verified references are reused; absent sources use the existing File
or Tree jobs and normal authorization. The coordinator binds each saved source to the completed File identity or Tree inventory. Materializing a writable layout verifies the bytes during copying or checks the independent reflink. A pending generation resumes at prerequisite processing. The selected prerequisites share an acquisition phase before execution, with one lookup or download per Association/Artifact pair. Declined prerequisites need no acquisition.

Each selected attempt is journaled before execution. If the mounted application directory or one of its subdirectories has the original Tree identity, Core runs the declared installer there. It checks the complete layout before the round, before using the application as an installer source, and before activation. Within the round, unchanged regular files reuse their checked digest using file identity and change timestamps. Each check still validates the marker, paths, types, sizes and layout. Explicit Verify, restart and recovery start with fresh checks.

For a separate or remapped Artifact, the coordinator prepares a CAS-independent workspace under `staging/prerequisite-<attempt-id>`. Tree paths, supporting files and empty directories retain their original layout. A standalone File uses the local name `prerequisite`. Consecutive selected steps using the same Association and Artifact can transfer the verified layout to the next attempt's marked workspace by no-replace rename. A changed layout is rebuilt. The executor receives the declared file and its containing directory. A definite outcome permits cleanup, while an ambiguous private workspace remains owned by its attempt. Progress retries interrupted cleanup. Linux uninstall checks
attempt workspaces for running processes and removes them before deleting their
journal. Windows Standard removal refuses ambiguous attempts and retained attempt
workspaces, preserving their journal until prerequisite progress can establish
safe cleanup.
No additional schema migration is needed.
The final map is independently copied into a new
writable `payload/` directory. On Linux its reproducible staging directory is
`staging/manifest-<generation-id>`; retry of the same saved plan discards only
that interrupted staging directory and rebuilds from verified sources. A
published generation is reverified on retry, never overwritten. The SQLite
activation transaction retires the former active generation, sets the new
state and switches the active pointer together after filesystem synchronization.
Any declared prerequisite, including an optional-only list, produces
`PrerequisitesPending` without changing the active pointer. Only completion of
the prerequisite lifecycle activates that generation.

The consent journal binds a generation to its exact saved plan fingerprint and
explicit selected prerequisite IDs; all required IDs must be selected. Each
round is single-use. Outcomes are recorded in manifest order (declined,
running, succeeded, failed, cancelled, ambiguous or verified reuse), with
timestamps, actual exit codes and diagnostics. The saved plan retains expected
exit codes and source identities. Failure or cancellation stops the round;
another attempt requires explicit retry authorization, including review of an
interrupted running attempt (recorded as ambiguous when progress is inspected
without an active coordinator, or when retry is confirmed).
Core checks the completed source registration and inventory for a recorded success. It reuses the latest successful or reused attempt
when its original success records an accepted exit code for the same prerequisite,
pinned plan fingerprint and generation. The final Ready
transition, retirement and active pointer change commit in one SQLite
transaction. An interrupted activation therefore retains the prior active
generation; explicit retry can recover after verifying prior completions.
Schema-7 generations and active pointers are preserved during migration;
previously activated pending generations remain unready, and no historic
consent or prerequisite completion is inferred.

An error retains the previous active generation and the pending journal with
its diagnostic. `install PLAN_ID` resumes that journal; another saved plan
cannot replace an unfinished preparation. Retired generations and their user
changes are preserved, including while a program is running. Each explicit
successful reinstall creates a new generation. `install status RELEASE_ID`
reports the active pointer, all retained generations and errors. `install
verify RELEASE_ID` is read-only and checks the marker, SHA-256, file sizes,
portable executable modes and exact layout of the active generation, independent
of readiness. It never repairs or executes a file.

`install uninstall RELEASE_ID --confirm` journals `Removing` for all owned
generations before deleting their working copies and staging on Linux. Tracked
or detected running programs block the operation. Retrying the same command
reconciles interrupted removal. The saved plans, verified source downloads and
CAS remain. Complete legacy Association/App removal is blocked while a Standard
generation owns a source; uninstall the Standard Release first. The retained
download references continue to protect CAS through normal collection. No data
outside the managed generation directories is removed.

Common installation acquisition, generation state, publication and verification
coordination uses the Windows adapter as well as Linux. Windows Play uses the
active generation UUID as its selection guard and records Job Object supervision
in the generation row before resuming the pinned executable. The watcher
retains occupancy after the Desktop closes and records completion after observed
job descendants exit. Windows Standard CLI installation, verification and
runtime-only removal use the shared generation state. The Windows-specific
`windows_generation_removals` journal references generation IDs and records
NTFS identities through Intent, Quarantined and Cleaning, with startup
reconciliation. Legacy removal tables retain their existing foreign keys.
A Windows Preparing generation with confirmed idle occupancy and no published root can be uninstalled by removing its journal references. Published generations require a complete verified owned layout and confirmed idle occupancy. A source copy failure during Windows Standard installation can recover a missing or corrupt completed-job CAS object using verified staging bytes, the published artifact member, or a targeted transfer through its source profile. Only the failed member copy is retried.
If the layout is incomplete, modified or contains unrecognized content, the
operation refuses removal and preserves it. Interrupted cleanup retains its
journal and source references until final SQLite deletion. Native prerequisite
execution remains unavailable in the CLI. Windows may leave unpublished staging for
manual inspection, as in its existing Tree installer; the Linux retry cleanup
policy does not apply to those directories. Windows retries a sharing violation
on a pinned open, flush or no-replace rename with bounded backoff. A rename
retry retains the checked temporary handle and its bytes. When publishing a sibling
name, Windows receives the leaf name and a null rename root, avoiding another
write-open of the pinned parent directory. Persistent contention
reports the operation and path in the generation error. A completed download
remains eligible for offline reuse.

### Windows applications on Linux

A Standard Windows plan on Linux uses the same saved plan, verified objects, generation layout and consent records as a native installation. The library stores the selected runtime executable in `library_meta` under `compatibility/<profile UUID>/<app UUID>`. The prefix lives under `prefixes/<profile UUID>/<app UUID>/pfx` in the content root and survives generation removal. Subsequent releases of the application use the bound runtime. A missing bound runtime requires restoring that external installation.

Wine receives an explicit WINEPREFIX. Proton receives its installed Steam client root and a private compatibility data path, with the container selected from its tool manifest and Steam library metadata. The Windows prerequisite supervisor starts the declared executable in a Windows job, waits for the job to empty and returns the full signed 32-bit exit code through an attempt-specific result file. Missing or incomplete completion evidence requires review before retry. Runtime and container distribution are external to the client.


## Cloud save state

Schema 10 extends schema 9 with private revision bases, pending snapshots, local path ownership and a filesystem apply journal. Migration creates empty Cloud Saves tables. Existing installations, Artifact content, runtime settings and prefixes retain their local identities. Existing saves start unclaimed. Enrollment follows the effective Server policy described below. Guest and PAT credentials cannot access private revision streams.

If you need to reopen the library with an older client, close all clients and back up the SQLite metadata and both marked library roots together before upgrading. Previous clients cannot open schema 10. To roll back, restore the matching backup as a unit. Keep any newer game saves separately before restoring an older backup.

Pending bytes and restore preimages reside in the local metadata database under the verified Server, user, application, group and format. The Artifact garbage collector does not own them. Account isolation applies inside App Depot. A person with access to the same OS account or its backups can read local saves and database contents. Use HTTPS for transport over untrusted networks.

Desktop exposes Cloud Saves in the signed-in application's detail view. Decky exposes the same controls in the fullscreen Cloud Saves tab. With application manifest version 2, Play and authenticated catalog reconnection request the source mapping for the target OS of the active installation. The account and group share one stream across compatible releases, artifacts and runtime layouts. An approved and effectively enabled binding can register its declared files on an active installation, including populated historical prefixes and transferred saves. An authenticated catalog refresh performs first synchronization while the game is idle. Local data seeds an empty stream, an empty device receives the remote revision, and independent changes enter revision conflict resolution. Repeated refreshes reuse the same binding and revision. Known overlapping claims from another account and pending recovery still require explicit handling. Path claims survive logout. Missing source resolution cannot authorize deletion. Restore revalidates installation identity, scope, ownership and local preimages. The app switch changes personal Server policy. Group preferences and scope review remain available. Both manifest version 2 and the account policy capability are required. Offline capture requires a previously registered plan and local ownership. Upload recovery rechecks the device identity, installation generation and live effective scope. Historical pending snapshots without generation evidence remain stored for review. The history view provides the current head, alternatives and explicit restore decisions. A decision can change the cloud head on other devices. The next local application uses verified revision content and the existing launch lifecycle.

For an initialized UTF-8 INI, restore can insert an absent declared scalar using the verified revision value. The adapter retains existing bytes, including the BOM, comments and original line endings, and rejects ambiguous sections, ordered properties and unsafe identifiers. A missing INI file still requires application initialization.

Windows observed roots include `winDocuments`, `winLocalAppData`, `winRoamingAppData` and `winSavedGames`. The last uses SHGetKnownFolderPath(FOLDERID_SavedGames) on Windows and the corresponding registered Shell Folders GUID within the actual Proton prefix on Linux. Redirected Windows folders remain subject to the existing local path authority and filesystem checks; guest drive aliases are resolved through the bound prefix’s dosdevices mapping and must stay within its drive_c volume. Unknown portable roots fail before capture or apply rather than becoming an empty inventory. No schema, stream identity or manifest version changes are required for the additive root.

Run the native lifecycle fixture from the Client repository with `python3 scripts/test-cloud-saves.py SERVER_CHECKOUT SERVER_BINARY`. It creates a loopback Server, imports the application-level Unreal Gold declaration and uses separate devices and libraries to verify post-exit publication and pre-launch restoration. By default the slot contains synthetic data. The optional `--test-slot` accepts an explicitly prepared test slot.

On a shared OS account, signing out preserves account-bound claims on observed game paths. An existing account's private queue stays in its original namespace. Importing an observed path for another account requires an explicit decision. Files already on disk remain accessible to the operating system. An interrupted cloud apply with outstanding filesystem changes blocks Play until the original account finishes recovery. Native Linux Unreal Gold uses numbered files beneath the writable installation's `Save` directory. The Linux x86-64 format does not establish compatibility with Windows or Proton saves.

### Reset App Depot

Close games and other App Depot clients that use this library. Choose **Reset App Depot** in Desktop Settings → Storage or Decky Settings. Desktop restarts to release its workers. The CLI equivalent is `app-depot library reset`; a terminal asks for confirmation. Use `--confirm` for unattended use. Normal root selection applies, including separate metadata and content roots.

Reset requires the matching marked library and exclusive access. It removes local credentials, profiles, queues, recognized managed installations, prefixes and cached content, then opens an empty database. Reset does not send API requests or revoke credentials on the Server. External game saves, independently installed runtimes, unknown files, other libraries and the application binaries remain. Steam shortcut removal in Gaming Mode is best effort. If reset fails, resolve the reported lock, credential or storage issue and retry.
