# Configuration and behavior reference

Start with the [workflow examples](../README.md). This reference covers the full
configuration rules and implementation details. Examples are independent; merge
fields into existing TOML tables rather than declaring a table twice.

## GitHub Action

The repository also publishes a colocated composite action backed by verified
native release binaries. It supports Linux x86-64, Windows x86-64, and Apple
Silicon macOS runners, and can run a task directly:

```yaml
permissions:
  contents: read

steps:
  - uses: actions/checkout@v4
    with:
      fetch-depth: 0

  - id: flux
    uses: ignition-is-go/cargo-flux@v0.11.8
    with:
      task: test
      affected: origin/${{ github.base_ref }}

  - if: steps.flux.outputs.outcome == 'completed'
    env:
      TASK_OUTPUTS: ${{ steps.flux.outputs['task-outputs'] }}
    run: echo "$TASK_OUTPUTS"
```

Omit `task` to install Cargo Flux and add it to `PATH` for later steps. `version`
defaults to the CLI version carried by the selected action release; it can be
overridden explicitly. `root` defaults to `.`. A full checkout is required when
using `affected` so Git can find the merge base.

The action exports `CARGO_FLUX_BIN`, the absolute path to its verified executable.
Use `"$CARGO_FLUX_BIN" run build` in later shell steps and pass this path to nested
helpers. This preserves the selected version when another setup step changes
`PATH`. Invoking `cargo flux` can select a different installed plugin because
Cargo searches `$CARGO_HOME/bin` before `PATH`.

The same action can configure a dedicated S3 cache client:

```yaml
- uses: ignition-is-go/cargo-flux@v0.11.8
  with:
    cache: s3
    cache-endpoint: ${{ secrets.CARGO_FLUX_S3_ENDPOINT }}
    cache-bucket: ${{ secrets.CARGO_FLUX_S3_BUCKET }}
    cache-access-key-id: ${{ secrets.CARGO_FLUX_S3_ACCESS_KEY_ID }}
    cache-secret-access-key: ${{ secrets.CARGO_FLUX_S3_SECRET_ACCESS_KEY }}
```

This exports masked `CARGO_FLUX_S3_*` credentials and storage settings, leaving
existing `AWS_*` compiler-cache credentials untouched. Flux uses the dedicated
credentials only for its native S3 client. `cache-region` defaults to
`us-east-1`; `cache-session-token` is optional. S3 transport is built into the
Flux binary. The action configures the environment; `flux.toml`
still owns task inputs, outputs, storage prefix and cache policy. With `task`,
set `cache-required: 'true'` to fail on cache errors.

When a task is supplied, the action exposes `outcome` (`completed` or `skipped`)
and `task-outputs`, a compact JSON object keyed by root task and output name.
GitHub expressions can read arbitrary values with
`fromJSON(steps.flux.outputs['task-outputs'])`. Setup-only use leaves both execution
outputs empty. Failed tasks remain failed action steps and do not promise a
report.

The action contains no JavaScript wrapper. Its composite steps download the
platform-native release archive, verify the published SHA-256 file, cache the
verified archive, extract it fresh, and invoke Cargo Flux with arguments passed
without shell expansion.


## Commands

```bash
cargo flux graph --root /path/to/repo
cargo flux topo --root /path/to/repo
cargo flux affected --base origin/main --root /path/to/repo
cargo flux plan build --affected origin/main --root /path/to/repo
cargo flux plan publish --stamp-args
cargo flux run build --affected origin/main --root /path/to/repo
cargo flux version
cargo flux stamp
cargo flux stamp 1.2.3
```

### `graph`

Prints the discovered workspace packages as an ASCII tree of native internal dependencies.

### `topo`

Prints packages in topological order.

### `plan <task>`

Prints the planned task execution tree for the given logical task.

The plan respects:

- package opt-in
- ecosystem-specific task variants
- cross-ecosystem bridges
- bridge traversal through native dependency chains

Use `--ordered` to print the actual execution order instead of the tree view:

```bash
cargo flux plan build --ordered --root /path/to/repo
```

Use `--stamp-args` to turn the unique Cargo, JavaScript and CMake packages in a task
plan into repeatable `--package=NAME` arguments:

```bash
cargo flux plan publish --stamp-args
cargo flux stamp "$VERSION" $(cargo flux plan publish --stamp-args)
```

This uses the plan's existing native and cross-ecosystem closure, so a publish
task can define exactly which manifests are release-stamped.

### Affected package and task filtering

Compare the current committed branch with the merge base of a target branch or
commit:

```bash
cargo flux affected --base origin/main
cargo flux plan test --affected origin/main
cargo flux run test --affected origin/main
```

`affected` prints package IDs such as `cargo:core` in native dependency order.
The `--affected BASE` option on `plan` and `run` limits execution to affected
packages. `--affected-from` is an alias for the same option.

Flux uses Git's three-dot merge-base semantics. New commits made only on the
base branch do not count as pull-request changes. The comparison uses committed
`HEAD` only; staged, unstaged, and untracked files are not included.

A changed file first affects its owning package. Flux then walks reverse native
and cross-ecosystem bridge dependencies, so changing a low-level package also
affects every transitive consumer. The normal task plan is materialized from
those affected entrypoints and then scoped to affected packages. Same-package
task dependencies, ordering, and batching are preserved; an unchanged upstream
package is not reintroduced merely because a task normally cascades to it.

Workspace-wide inputs such as `flux.toml`, root workspace manifests, lockfiles,
`.cargo/config.toml`, and Rust toolchain files affect every package. Files that
cannot be assigned to a current package are also treated conservatively as
workspace-wide changes. This handles shared inputs and deleted packages without
silently skipping required CI work.

Repositories can exclude committed paths that do not affect build or test
behavior. Patterns are relative to the workspace root and use glob syntax:

```toml
[affected]
ignore = ["AGENTS.md", "docs/**"]
```

Ignored paths are removed before Flux decides whether the diff is empty. If all
changed paths are ignored, `affected` prints no packages and affected `plan` or
`run` commands schedule no root or package tasks. Only list files whose changes
cannot alter task behavior or package outputs.

The base ref must exist locally. CI should fetch the target branch with enough
history for Git to find a merge base. A missing or shallow base is an error, not
an empty affected set. An empty diff succeeds, and `run` reports that there is
nothing to run.

### Named package selections

Define product boundaries separately from task participation:

```toml
[selections.product]
roots = ["cargo:server", "cargo:web"]
cargo_publishable = true
dependencies = true
bridges = false

[selections.workspace]
all = true

[tasks.check]
selection = "product"
autoapply = "none"
workspace_batchable = true
cargo = ["cargo", "clippy", "--locked", "--all-targets"]
```

`roots` resolve package identities using the same scoped syntax as bridges;
unknown or ambiguous roots fail. `cargo_publishable` adds Cargo packages whose
`publish` policy allows publication, including inherited workspace policies and
restricted registries. `dependencies` follows runtime/build dependencies;
`bridges` additionally follows declared cross-language bridges. Neither option
includes test-only dependencies in the product closure.

Selection is intersected with affected consumers and normal task availability.
Test-only dependencies, including renamed and target-specific dependencies,
participate in affected analysis without introducing build-order cycles.
Unshipped reverse dependents do not join the product merely because they depend
on a changed library. Empty selected scopes skip root work too.

```bash
cargo flux select product
cargo flux select product --affected origin/main --stamp-args
cargo flux plan check --affected origin/main
cargo flux run check --selection workspace
```

The task's `selection` is the default for both `plan` and `run`; CLI
`--selection` overrides it. Selection does not itself opt a package into a task.
`select` queries the package set without executing tasks or tool probes.

### Workspace-root tasks

A task can define a `root` command that runs once from the workspace root rather
than once per package:

```toml
[tasks.prepare]
root = ["bun", "install"]

[tasks.check]
root = ["./tools/check-workspace.sh"]
depends_on = ["prepare"]
autoapply = "all"
cargo = ["cargo", "check"]
```

`cargo flux run check` runs `prepare` once, the root `check` once, and then the
participating package checks. Root variants appear as `workspace:check [root]`
in plans and progress output. A package task may depend on a root-only task; the
root dependency runs once before package work. A root variant can depend only on
tasks that also define a root command, which keeps dependency scope explicit.

Root-only workflows can capture the final command's stdout, gate dependent
tasks, and execute structured argv steps without a shell script:

```toml
[tasks.calculate-version]
root = ["cargo", "flux", "version"]
outputs = { version = "stdout" }

[tasks.publish-production]
depends_on = ["calculate-version"]
when = { output = "calculate-version.version", nonempty = true }
root_steps = [
  ["cargo", "flux", "stamp", "${calculate-version.version}"],
  ["cargo", "update", "--workspace"],
  ["cargo", "fmt", "--all"],
  ["git", "add", "-A"],
  ["git", "commit", "-m", "chore(release): v${calculate-version.version}"],
]
```

`root` and `root_steps` are mutually exclusive. Steps run sequentially and stop
on the first real failure. Output substitution is supported only in argv
commands, where the full substituted value remains one argument and cannot be
reinterpreted as shell source. Empty stdout is a produced empty value, so the
`nonempty` condition skips `publish-production` and its dependent chain
successfully. A missing or failed producer is not treated as an empty output.
Dynamic outputs and conditions are currently restricted to root-only tasks so a
single value cannot be ambiguously assigned to many package executions.

`cargo flux run TASK --report report.json` writes a stable JSON report containing
the requested outcome (`completed` or `skipped`) and nested task outputs. Reports
can be adapted without loading a workspace:

```bash
cargo flux report github-output --input report.json --output-file "$GITHUB_OUTPUT"
```

With `--affected`, reachable root variants run once when the committed diff is
nonempty. An empty diff skips both root and package work. Root tasks are omitted
from `plan --stamp-args` because they are not packages.

### Intermediate-file caching

Root-only tasks can opt into content-addressed caching of declared files and
captured task outputs:

```toml
[tasks.bundle]
root = ["bun", "build", "src/main.ts", "--outfile", "dist/app.js"]
cache = { inputs = ["src/**/*", "package.json", "bun.lock"], paths = ["dist"], env = ["NODE_ENV"], tools = [["bun", "--version"]] }
```

The default store is `.flux/cache` in the workspace. Add it to `.gitignore`, or
set `[cache] directory = "/path/to/cache"`. To use S3-compatible storage:

```toml
[cache.s3]
bucket = "build-cache"
endpoint = "http://localhost:9000" # omit for AWS S3
prefix = "cargo-flux/v1"
timeout_seconds = 120
```

The default S3 operation deadline is 120 seconds. Set `timeout_seconds = 0`
to disable it for task caches, snapshots and artifacts. A stalled transfer can
then wait until cancelled. Connection attempts, retries and multipart cleanup
remain bounded.

The native S3 adapter uses `CARGO_FLUX_S3_ACCESS_KEY_ID` and
`CARGO_FLUX_S3_SECRET_ACCESS_KEY`, optional `CARGO_FLUX_S3_SESSION_TOKEN`, and
`CARGO_FLUX_S3_REGION` (default `us-east-1`). It does not read ambient compiler
credentials or cloud identity providers. Credentials are not placed in Flux
configuration, argv, reports or cache manifests. Transfers stream with bounded
memory, multipart uploads and complete-operation deadlines. Failed multipart
uploads are aborted when their upload ID is known. No external storage CLI is
needed; MinIO and other S3-compatible endpoints use the same native client.

For action-provided settings, use `bucket_env = "CARGO_FLUX_S3_BUCKET"` and
`endpoint_env = "CARGO_FLUX_S3_ENDPOINT"` instead of literal values. Each field
accepts a literal or an environment reference, not both. Planning does not need
the secret values.

Keys include input content and executable modes, resolved commands, declared
environment/tool probes, dependency task outputs, source location, OS, and
architecture. Declare all inputs that influence the result. Missing input
patterns disable reuse; inputs are checked again before saving so a concurrent
edit cannot publish outputs under an obsolete key. Failed tasks never save.
Use `optional_inputs` for configuration that may not exist yet; creating or
removing those files changes the key. Environment declarations support patterns
such as `CARGO_PROFILE_*` and `CARGO_TARGET_*`.

A hit restores the declared intermediate files, then **always executes the task**.
Cargo decides whether restored compiler outputs satisfy its freshness checks.
Task stdout and output conditions come from the current execution, never a
previous successful run. Archives are verified in staging before promotion;
unexpected paths, links, checksums, and incomplete archives are rejected. Stale
files in declared output trees are removed. Cache failures fall back to task
execution. Plans label cached root tasks; run logs distinguish hits, misses,
saves, and failures.

```bash
cargo flux run bundle --no-cache
cargo flux run bundle --cache-required
cargo flux run bundle --cache-hit-required
```

`--cache-required` makes cache preparation, transfer, integrity and save errors
fatal while still allowing a normal miss. `--cache-hit-required` additionally
fails on misses before executing the task. A hit still runs the command. Both conflict with
`--no-cache`; these execution policies do not change cache keys.

Cache restoration never substitutes for a validation or test result. Known root-task
cache keys are prefetched with up to four concurrent downloads before execution. Downloads
are staged, then their keys are rechecked at the task boundary before restoration.
Keys depending on runtime outputs or unavailable inputs defer until they can be
resolved. A prerequisite changing an input invalidates the prefetched entry.

For compiler snapshots and cross-job artifacts, explicit storage operations use
the same configured store, compressed archives and native S3 transport:

```bash
cargo flux run build
cargo flux storage save --plugin cargo --key compiler-compatible-scope --path target
cargo flux storage restore --key compiler-compatible-scope --path target
cargo flux storage save --key artifacts/run-123/linux --path dist --path target/release/server
cargo flux storage restore --key artifacts/run-123/linux --path dist --path target/release/server --required
```

Restore accepts repeated `--key` arguments, tried in order. A missing optional
snapshot is a normal miss; `--required` makes missing release artifacts fatal.
Explicit keys are scoped by the caller: compiler snapshots need compiler,
platform, flags and scope compatibility; cross-job artifacts need immutable run
and source identities. Storage operations never skip build/check/test commands.
With `--nearest PREFIX`, keys are `PREFIX/tree/<git tree>` instead:
restore tries `HEAD`'s tree, the tree the `--lane` last saved, then up to
`--depth` ancestor trees, and save skips the upload when restore hit the same
tree and the saved paths have not gained, lost or resized a file since. See the README section on keying snapshots by source tree.
Snapshots preserve executable modes, sparse holes and exact file timestamps;
fetched contents are verified in staging before existing outputs change.

Snapshots are content-addressed. A save writes a small zstd-compressed JSON
manifest to `objects/v3/<sha256 of key>`, listing each file's path, mode,
modification time, size, allocated extents and SHA-256 digest. File contents
live in shared, immutable packs under `cas/packs/<sha256 of pack>`. A pack holds
about 64 MiB of uncompressed blobs, each compressed as an independent zstd
frame, and each manifest entry names its blob's pack, offset and length.

A save reuses every blob named by the manifest that this checkout last restored
or saved for the same paths, once a request confirms that each referenced pack
still exists. All other blobs go into new packs. An unchanged tree uploads only
its manifest, and a one-file change uploads one pack. Packs are named by their
contents, so an identical re-upload replaces nothing.

A restore keeps every local file whose content already matches its manifest
entry, fetches the missing blobs with byte-range requests, deletes files and
directories that the manifest does not list, and then sets modes and
modification times. The result equals the saved tree. Blobs are downloaded and
verified in a staging directory before any existing output changes. Matching
files are recognized without reading them: `.flux/storage/hashes-v1.json`
remembers each file's digest together with its device, inode, size,
modification time and status-change time. A program cannot set the
status-change time, so any write invalidates the entry. Platforms without that
field hash candidate files of the right size instead.

Storage hashes, compresses and decompresses with up to eight workers. Large
ranges are fetched as concurrent 8 MiB requests. Sparse files are restored with
their holes. Temporary packs and staging are removed on success or failure.

A manifest that names a pack the store no longer holds, or that uses a newer
format, is skipped like a miss when the restore is optional.

Garbage collection is explicit. Nothing else bounds pack growth, and a
lifecycle rule on `cas/` would delete packs that live manifests still reference:

```bash
cargo flux storage gc --max-age-days 14
cargo flux storage gc --max-age-days 14 --dry-run
```

`gc` deletes `objects/v3/` manifests older than `--max-age-days` (when given),
then deletes packs that no remaining manifest references. A pack is deleted only
after it has been unreferenced for `--grace-hours` (default 24) across `gc`
runs and was uploaded at least that long ago. The first-seen times are kept in
`cas/unreferenced.json`. The grace period protects saves that are still running.
A save that reuses a pack in the last moments of its grace period can lose it,
and a later restore of that snapshot is then a miss rather than a corrupt tree.
Run `gc` on a schedule, for example nightly. Age is measured from the save, so a
snapshot restored unchanged for longer than `--max-age-days` expires and the
next run rebuilds and saves it. A bucket lifecycle rule may expire `objects/`
by age, but never `cas/`. `gc` leaves `objects/v2/` archives and lane pointers
alone.

Snapshot selection is an optional ecosystem-plugin capability. `storage save`
without `--plugin` archives all declared inputs, including empty directories.
With `--plugin NAME`, that plugin selects from the declared files and controls
whether empty directories are included. Storage validates the selection, owns
archive integrity and transport, and holds the plugin's preparation guards through
verification and upload. Repeated `--plugin-option KEY=VALUE` arguments belong to
the selected plugin; unsupported providers and options fail explicitly. Restore
uses the archive alone and does not require a language plugin.

Declare reusable snapshot contracts in `flux.toml` to share paths, plugin choice
and plugin-owned options across invocations:

```toml
[snapshots.rust-build]
plugin = "cargo"
paths = ["target"]

[snapshots.rust-build.options]
manifest_paths = ["Cargo.toml"]

[snapshots.assets]
paths = ["dist"]
```

```bash
cargo flux storage save --snapshot rust-build --key compiler-compatible-scope
cargo flux storage restore --snapshot rust-build --key compiler-compatible-scope
cargo flux storage save --snapshot assets --key artifacts/run-123/assets
```

Snapshot paths are relative to the workspace root. `--snapshot NAME` uses the
whole named contract and cannot be combined with `--path` or `--artifact`, or
with inline `--plugin`/`--plugin-option` save flags. Inline saves remain available
for one-off use. A contract without a plugin includes all declared files and
empty directories. The `options` table is passed intact to the selected plugin;
Cargo accepts `manifest_paths` as an array, including multiple independent
workspaces sharing one target directory. Unknown Cargo options and invalid types
fail explicitly. CLI `manifest-path=PATH` remains supported as a repeated option.
Restore reads only the named paths, without instantiating the plugin or requiring
its metadata. Saving a snapshot does not delete local build outputs or schedule
cleanup.

The Cargo plugin records optional package provenance for structured,
non-interactive Cargo compilation commands. Root tasks, package tasks and batched
Cargo tasks use the same execution path. Standard output and task-output capture
retain their existing behavior. Interactive execution and opaque shell commands
continue through their existing paths.

The Cargo plugin's internal compiler adapter captures Cargo's manifest, package
version and unit hash at compilation time. The plugin checks these against Cargo's
package reports and compiler fingerprints before writing `.flux-compiler-units.json`
inside each compiler cache directory. Mutable output aliases provide no ownership
proof. Earlier alias-based records remain unknown. Environment compiler wrappers
are forwarded. Configured wrappers, workspace wrappers, custom compilers, explicit
Cargo config overrides and Clippy use their existing execution paths with unknown
provenance. Failed builds preserve prior records. Unavailable or unwritable
provenance leaves successful builds successful. Missing or invalid records leave
unit identities unknown during snapshot selection. No new build command is
required.

Compiler snapshots saved with `--plugin cargo` select Cargo units using declared
package sources, enabled features and fingerprint dependency relationships.
Recorded local units from obsolete package versions and incremental sessions
are excluded from the archive. Existing cached units with unknown provenance
are retained when their dependency graph remains usable.
Files in the producer's target directory remain available after saving. The
caller can remove that directory after a successful upload.

Declare each independent workspace sharing a target directory with repeated
`--plugin-option manifest-path=PATH` on `storage save --plugin cargo`.
The default manifest is `Cargo.toml`. Selection uses offline Cargo metadata and
the declared workspaces' lockfiles. Existing Cargo profile locks are held while
the snapshot is prepared. Complete builds before saving.

Compiler snapshots and generic artifacts are saved in the content-addressed
format. Restore tries `objects/v3/`, then the sharded `objects/v2/` archives and
legacy `objects/` snapshots, so existing keys stay warm across this update.
Older releases do not read `objects/v3/`, so a key saved only by this release is
a miss for them, not an error.

Restore checks free space before writing the files it fetches, and for legacy
archives before downloading and before extracting. `--reserve-bytes N` preserves additional free
space on each filesystem involved. Insufficient space skips an optional
snapshot. A required restore fails and preserves existing outputs. These checks
use available space at the time of admission. Concurrent writers can consume
space during a restore.

Native S3 transfers use up to four concurrent 8 MiB upload parts. Snapshot
packs download as up to sixteen concurrent ranges; packs never change, so the
ranges need no ETag. Legacy archives download as four concurrent ranges pinned
to one ETag. Storage
reports hash, compression, verification, transfer and extraction times to stderr,
including compressed byte counts and download throughput, so CPU and disk work
can be distinguished from transfer costs.

Named artifact contracts keep shared file lists in `flux.toml`:

```toml
[artifacts]
linux = ["target/release/server", "dist"]
```

Use `storage save --key run-123 --artifact linux` and
`storage restore --key run-123 --artifact linux --destination prebuilt --required`
to transfer that contract between jobs.

`storage key --plugin cargo --scope validation --selection product` prints a key
based on compiler identity, platform, flags, source location and selected packages. Add
`--affected BASE` for a narrower package pool; an empty selection prints no key.
Source/manifest/lockfile content changes deliberately do not orphan compiler
snapshots. The published `storage cargo-key` spelling remains a compatibility
alias for the Cargo plugin. Cargo makes the final freshness decision.
`storage sources` records tracked source timestamps alongside the snapshot; `storage sources --restore`
restores timestamps only for byte-identical files and touches changed content.
Use repeated `--include PATH` for watched, ignored inputs.

The setup action also accepts optional `toolchain`, `components`, `targets`,
`compiler-cache: 'true'`, `compiler-cache-read-only` and `compiler-cache-prefix`.
Compiler caching uses the dedicated Flux S3 client. Credential aliases needed
by sccache are passed only to its isolated daemon, leaving the job's existing
credential environment unchanged.
The daemon has no idle timeout, because a server restarted by a later step would
have no credentials; the runner stops it when the job ends.

The repository includes an explicit MinIO integration test:

```bash
# Supply CARGO_FLUX_S3_ACCESS_KEY_ID / SECRET_ACCESS_KEY for a dedicated test bucket.
FLUX_TEST_S3_ENDPOINT=http://localhost:9000 \
FLUX_TEST_S3_BUCKET=cargo-flux-canary \
cargo test --test task_cache minio -- --ignored --nocapture
```

It restores artifacts, verifies bytes and executable permissions, rejects a
truncated remote archive, and verifies repair. Owned test prefixes are normally
removed afterward; `FLUX_TEST_S3_KEEP=1` leaves them for inspection.
`FLUX_TEST_CANARY_INPUT=/path/to/binary` uses an actual build artifact as input.

### `run <task>`

Executes the planned tasks in dependency order.

Flux prints a `[m/n]` progress prefix as tasks start. When an ecosystem plugin batches multiple ready tasks into one execution unit, Flux shows a range like `[3-7/20]`.

By default, each task runs from its package directory. Ecosystem plugins may override that execution strategy for specific tasks when it is safe to do so. Today the Cargo plugin uses this hook for `workspace_batchable` tasks.

### `version`

Prints the next semantic version to stdout. Pure query, no side effects.

Flux determines the version by:

1. Finding the latest production git tag (`vX.Y.Z`, no prerelease suffix)
2. Collecting all commit subjects since that tag
3. Parsing conventional commits to determine the bump level, following
   [Conventional Commits v1.0.0](https://www.conventionalcommits.org/en/v1.0.0/):
   - `fix:` commits produce a patch bump
   - `feat:` commits produce a minor bump
   - a `!` after the type/scope (`feat!:`, `refactor!:`, …) or a `BREAKING CHANGE`
     footer on **any** type produces a major bump
   - **all other types** (`docs`, `chore`, `style`, `refactor`, `perf`, `test`,
     `build`, `ci`, and non-conventional subjects) have no implicit SemVer effect
     and produce **no release**
4. Resolving the current branch to a release channel via `[channels]` in `flux.toml`
5. For prerelease channels, appending `-channel.N` where N is one more than the highest existing tag

When step 3 finds no release-worthy commit, `cargo flux version` prints nothing
to stdout and exits 0. Capturing it as a root task output and using a `nonempty`
condition, as shown above, turns that result into a successful skipped release
chain without hiding genuine calculation or publishing failures.

```bash
cargo flux version              # auto-detect channel from current branch
cargo flux version --channel beta  # override channel
```

### `stamp [version]`

Writes a version string into selected Cargo, JavaScript and CMake workspace manifests.

- If a version argument is provided, stamps that literal string.
- If omitted, calculates the next version the same way as `version`.
- `--exclude-version VERSION` skips packages currently at that version.
- Repeated `--package/-p NAME` arguments select an explicit subset.
- Repeated `--exclude NAME` arguments remove packages from the selection.

Flux updates dependency requirements only when the dependency target is also
selected. In particular, an app may be stamped while a path/workspace dependency
on an intentionally unversioned `0.0.0` package remains unchanged.

For a CMake package, Flux rewrites only the `VERSION` argument of the first
`project()` command and leaves the rest of `CMakeLists.txt` unchanged. CMake
accepts only numeric versions there, so a prerelease or build suffix is dropped:
`1.2.3-beta.1` is written as `1.2.3`. A `project()` without a literal `VERSION`
is skipped. uv packages are never stamped.

Prints each modified file path to stderr and the stamped version to stdout.

```bash
cargo flux stamp                         # calculate and stamp
cargo flux stamp 2.0.0                   # stamp an explicit version
cargo flux stamp 2.0.0 --exclude-version 0.0.0
cargo flux stamp 2.0.0 -p public-sdk -p release-app
cargo flux stamp 2.0.0 --exclude some-private-crate
```

A repository can make version exclusions the default in `flux.toml`; command-line
exclusions are additive:

```toml
[stamp]
exclude_versions = ["0.0.0"]
```

## Release Channels

Release channels map git branches to version strategies. They are configured in `flux.toml`:

```toml
[channels]
main = "production"
dev = "canary"

[channels."release/beta"]
channel = "beta"
prerelease = true

[channels."release/*"]
channel = "rc"
prerelease = true
```

Shorthand `branch = "channel-name"` implies `prerelease = false` and produces stable versions like `1.2.0`.

Table form `{ channel = "...", prerelease = true }` produces prerelease versions like `1.2.0-beta.3`.

Branch names support trailing `*` for glob matching. Exact matches take priority over globs.

### Self-publishing example

A single-package workspace can compose versioning, stamping, Git, and publishing
as structured commands. No task name is special and no shell guard is required:

```toml
[channels]
main = "production"

[tasks.calculate-version]
root = ["cargo", "flux", "version"]
outputs = { version = "stdout" }

[tasks.publish-production]
depends_on = ["calculate-version"]
when = { output = "calculate-version.version", nonempty = true }
root_steps = [
  ["cargo", "flux", "stamp", "${calculate-version.version}"],
  ["cargo", "update", "--workspace"],
  ["cargo", "fmt", "--all"],
  ["git", "add", "-A"],
  ["git", "commit", "-m", "chore(release): v${calculate-version.version}"],
  ["git", "tag", "v${calculate-version.version}", "-m", "Release ${calculate-version.version}"],
  ["git", "push", "origin", "HEAD", "v${calculate-version.version}"],
  ["cargo", "publish"],
]
```

Then run:

```bash
cargo flux run publish-production --report release-report.json
```

A docs-only or chore-only commit makes `calculate-version.version` empty, so the
publish task is reported as `skipped` and the command exits successfully. A real
versioning, stamping, Git, or publishing error still fails the run.

## Core Model

`cargo-flux` has four separate concepts:

1. Workspaces
2. Logical tasks
3. Bridges
4. Task dependencies

### Workspaces

Each ecosystem plugin discovers the packages that belong to that ecosystem's workspace.

### Logical tasks

Logical tasks are repo-level names like `build`, `test`, `lint`, or `generate`.

They are defined once in `flux.toml`, with different command variants per
ecosystem. A `root` variant runs once at the workspace root and can coexist with
package variants for the same logical task.

### Bridges

Bridges are package-level declarations that tell Flux when work needs to cross ecosystem boundaries.

Example:

- a TypeScript package may need a Rust crate to run `build` first
- a Rust crate may need a Python package to run `generate` first

Bridges are package relationships, not task-specific edges. Flux carries the current task name across the bridge.

### Task dependencies

Task dependencies are repo-level relationships between logical tasks.

Example:

- `build` may depend on `test`
- `publish` may depend on `build`

Package dependencies apply per package: Flux runs the dependency task on the
same package before the dependent task. Root variants follow root variants with
the same names and run once before package execution.

## How Workspace Discovery Works

Flux does not recursively crawl every manifest it can find. It respects the native workspace declarations for each ecosystem.

### Cargo

Flux reads the root `Cargo.toml` and uses:

- `[workspace].members`
- `[workspace].exclude`

Only listed workspace members are discovered.

### JavaScript

Flux reads:

- root `package.json` `workspaces`
- root `pnpm-workspace.yaml`

Only listed workspace packages are discovered.

### uv / Python

Flux reads the root `pyproject.toml` and uses:

- `[tool.uv.workspace].members`
- `[tool.uv.workspace].exclude`

Only listed workspace members are discovered.

### CMake

CMake has no workspace manifest. Flux walks the repository and treats each
`CMakeLists.txt` that contains a `project()` command as a package:

- The package name is the first argument of the first `project()` command.
- The package version is the argument after its `VERSION` keyword, if any.
- A `CMakeLists.txt` without `project()` belongs to an enclosing project through
  `add_subdirectory()` and is not a package.
- Tasks run in the directory that contains the `CMakeLists.txt`.

The walk skips the ignored directories below, directories named `build` or
`_deps`, and any directory that contains `CMakeCache.txt`, so configured build
trees and fetched dependencies are not discovered.

CMake packages have no internal dependencies and no manifest metadata for task
opt-in. A CMake package receives a task in one of two ways:

- `autoapply = "all"` seeds it when no package explicitly opts into the task.
- `autoapply = "inherit"` passes it along a bridge from another package, such
  as `bridges = ["cmake:hyprcolumns"]` in a `Cargo.toml`.

### Ignored directories during expansion

When expanding workspace globs, Flux ignores common generated and vendored directories:

- `node_modules`
- `.git`
- `target`
- `.venv`
- `dist`

This prevents false package discovery from installed dependencies or build artifacts.

## How Native Dependencies Work

Flux tracks native internal dependencies so it can understand topology and walk toward bridge declarations.

It only treats explicitly local/workspace references as internal workspace dependencies.

### Cargo internal dependency detection

Cargo dependencies are considered internal only if they use:

- `path = "..."`
- `workspace = true`

Flux ignores external crates, even if their names match workspace packages.

### JavaScript internal dependency detection

JavaScript dependencies are considered internal only if their version specifier uses:

- `workspace:`
- `file:`
- `link:`
- `portal:`

Flux ignores registry dependencies like `react`, `typescript`, or published internal package names.

### uv internal dependency detection

uv dependencies are considered internal only if the dependency is backed by a local/workspace source in:

- `[tool.uv.sources]`

Flux ignores normal published Python dependencies.

## Dev Dependency Policy

Dev-only dependency edges are ignored when building topology by default.
A task can set `include_dev_dependencies = true` to include them in its native
cascade and prerequisite ordering. Use this with `cascade = "all"` for Cargo
publication: Cargo resolves dev dependencies when packaging, so their workspace
crates must already be published. Self dev dependencies are ignored; real cycles
between different packages are reported before execution. Ordinary build tasks
keep the default and do not inherit publication-only ordering.

```toml
[tasks.publish]
include_dev_dependencies = true
cascade = "all"
autoapply = "inherit"
cargo = ["cargo", "publish", "--locked"]
```

Ignored dependency types:

- Cargo `dev-dependencies`
- npm `devDependencies`
- uv dev groups / dev dependencies

Flux currently still considers certain non-dev dependency types where they are part of normal package relationships, such as Cargo `build-dependencies`, npm `peerDependencies`, and uv optional dependencies, but only when they are explicitly local/workspace references.

Flux also prints warnings to stderr when a workspace package references another workspace package from a special dependency section such as Cargo `dev-dependencies`, Cargo `build-dependencies`, npm `devDependencies`, or uv dev dependency groups. These warnings do not change planning; they are just a signal that the repo is depending on workspace packages through non-runtime sections.

## Retrying Failed Commands

A task can judge a failed command by the end of its stderr: run it again, count
it as done, or fail as usual.

```toml
[tasks.fetch]
retry_when = ['Could not connect to server']
retry_delay = 5
retry_attempts = 4
cargo = ["cargo", "fetch", "--locked"]
```

- `retry_when` lists patterns that run the same command again. A pattern with a
  group named `at` that captures an HTTP date, such as
  `Wed, 09 Dec 2026 08:23:41 GMT`, waits until a few seconds past that time.
  Otherwise Flux waits `retry_delay` seconds (default 10).
- `done_when` lists patterns that mean the command refused work that is already
  done, so the task succeeds.
- `retry_attempts` caps how many times the command runs (default 30).

Patterns are [regular expressions](https://docs.rs/regex/latest/regex/#syntax).
When both kinds match, the one that matches later in stderr decides, because a
command reports what it stopped on last. Every other failure fails at once.
Flux relays a judged command's stderr through a pipe, so the command does not
see a terminal there. A command that is judged should be safe to run twice.

The settings apply to every command of the task: package commands, `root` and
`root_steps`. Flux refuses them beside `workspace_batchable`, because a batch's
failure does not say which package it was about.

### Plugin Failure Rules

Language plugins add the rules they know for their own tools to every structured
command they recognize, without any setting. A shell string reaches no plugin,
and a batched command is never judged.

- **cargo publish.** Cargo's `crate <name>@<version> already exists on ... index`
  and crates.io's ``crate version `<version>` is already uploaded`` count as
  done, so a release that stopped part way can run again. crates.io limits new
  crates and new versions per account, so another release on the same account
  can use up the allowance part way through a publish. A 429 that names a time
  waits until then and publishes the same crate again; crates.io checks the
  limit before storing the upload, so the crate was not published. A 429 that
  names no time, such as the daily limit on versions of one crate, fails.
- **npm publish.** The npm registry's
  `You cannot publish over the previously published versions` counts as done.
  Its other refusal, `Cannot publish over previously published version`,
  answers a version that was unpublished, so it still fails.

A task that publishes through a shell string names the refusal itself:

```toml
[tasks.publish]
cascade = "all"
autoapply = "inherit"
done_when = ['You cannot publish over the previously published versions']
cargo = ["cargo", "publish", "--locked"]
bun = "cp package.json package.json.bak && bun ./apply-publish-config.ts && npm publish --access public; status=$?; mv package.json.bak package.json; exit $status"
```

## Task Definitions

Logical tasks are defined in a repo-level `flux.toml`.

Example:

```toml
[tasks.build]
depends_on = ["test"]
workspace_batchable = true
variables = ["mode"]
cargo = ["cargo", "build"]
npm = ["npm", "run", "build"]
pnpm = ["pnpm", "build"]
yarn = ["yarn", "build"]
bun = ["bun", "run", "build"]
uv = ["uv", "run", "python", "-m", "build"]

[tasks.test]
autoapply = "inherit"
cargo = ["cargo", "test"]
npm = ["npm", "run", "test"]
uv = ["uv", "run", "pytest"]

[tasks.publish]
cascade = "all"
cargo = ["cargo", "publish"]

[tasks.docker]
default = ["docker", "build", "."]
```

### Supported task variants

Each task can define commands for:

- `root` (runs once from the workspace root)
- `default`
- `cargo`
- `npm`
- `pnpm`
- `yarn`
- `bun`
- `uv`
- `cmake`

`default` is a shared fallback command for tasks that are the same across ecosystems.

Example:

```toml
[tasks.docker]
default = ["docker", "build", "."]
```

For JavaScript packages, Flux prefers the detected package-manager-specific variant, then falls back to `npm`, then to `default` when present.

### `depends_on`

Tasks can depend on other logical tasks:

```toml
[tasks.build]
depends_on = ["test"]
cargo = ["cargo", "build"]

[tasks.test]
cargo = ["cargo", "test"]
```

For package variants, Flux schedules the dependency task on the same package
before the dependent task. A package task can also depend on a root-only task;
that root command runs once before package execution. Root variants resolve
`depends_on` only through other root variants.

This composes with cascades and bridges. If `build` appears on a package because it was an entrypoint, a cascaded dependency, or a bridged package, `build`'s task dependencies are applied there too, subject to the dependency task's own `autoapply` and `cascade` settings.

### `workspace_batchable`

Tasks can opt into workspace-native batching:

```toml
[tasks.check]
workspace_batchable = true
cargo = ["cargo", "check"]
```

This does not change planning semantics. Flux still plans package-task nodes first and respects dependency ordering.

Batching only happens at execution time. Compatible Cargo tasks may be combined across native dependency layers because Cargo itself understands the workspace dependency graph. Flux does not batch across task dependencies, ecosystem bridges, non-Cargo tasks, different commands or arguments, or different variable environments.

Today this is implemented for Cargo commands. When multiple Cargo packages have the same logical task and that task is marked `workspace_batchable`, Flux can collapse them into a single workspace Cargo invocation such as `cargo check -p a -p b -p c`.

This is an execution optimization only. The dependency graph, task availability rules, failure policy, and plan output still operate on package-task nodes. Batched Cargo commands run from the workspace root; unbatched commands retain their package working directory.

### `retry_when`, `done_when`, `retry_attempts` and `retry_delay`

Judge a failed command by the end of its stderr: run it again, or count it as
done. See [Retrying Failed Commands](#retrying-failed-commands).

```toml
[tasks.publish]
done_when = ['You cannot publish over the previously published versions']
npm = "npm publish --access public"
```

### `ecosystem_depends_on`

Tasks can also declare ecosystem-scoped dependency searches.

Example:

```toml
[tasks.build]
npm = ["npm", "run", "build"]

[tasks.build.ecosystem_depends_on]
js = ["cargo:gen"]
```

This means:

- when Flux runs `build` on a JS package
- it searches the reachable dependency tree from that package
- any reachable Cargo package is asked to run `gen` before the JS `build` continues

This is different from `depends_on`:

- `depends_on` adds same-package task dependencies like `pkg:build -> pkg:test`
- `ecosystem_depends_on` searches the reachable package graph for another ecosystem and schedules a different task there

### `autoapply`

`autoapply` controls whether a task is available on a package without that package explicitly opting into it.

Default:

- `"none"`

Supported values:

- `"none"`
- `"inherit"`
- `"all"`

Example:

```toml
[tasks.test]
autoapply = "inherit"
cargo = ["cargo", "test"]
```

Behavior:

- `none`: only explicit opt-ins can receive the task
- `inherit`: the task can be inherited through bridges, task dependencies, or native cascade rules
- `all`: same as `inherit`, and if no package explicitly opts into the task, Flux seeds the task on every compatible package

### `cascade`

`cascade` controls how far a task can spread across packages.

Supported values:

- `"none"`
- `"bridge-only"`
- `"all"`

Default:

- `"bridge-only"`

Behavior:

- `none`: the task only runs on packages that explicitly opt into it
- `bridge-only`: the task can cross bridges, but it does not run on same-ecosystem dependency chains
- `all`: the task also runs on same-ecosystem dependencies and their dependencies

Examples:

```toml
[tasks.publish]
cascade = "all"
cargo = ["cargo", "publish"]
```

```toml
[tasks.publish-docker]
cascade = "none"
default = ["docker", "push", "${image}"]
```

### `variables`

Tasks can declare required variables:

```toml
[tasks.build]
variables = ["mode"]
npm = ["npm", "run", "build:${mode}"]
```

If a package opts into `build`, it must provide every variable named in `variables`.

This lets Flux fail early with a clear configuration error even if the command shape itself would not have surfaced the missing value until later.

The contract is:

- task definition in `flux.toml` declares which variables are required
- package opt-in in the native manifest provides the values
- task command may interpolate those values with `${name}`

Example:

```toml
[tasks.build]
variables = ["mode"]
npm = ["npm", "run", "build:${mode}"]
```

```json
{
  "name": "@repo/web",
  "flux": {
    "tasks": {
      "build": {
        "variables": {
          "mode": "production"
        }
      }
    }
  }
}
```

If `@repo/web` opted into `build` but did not supply `mode`, Flux would fail during task resolution with a configuration error instead of silently planning an invalid command.

`cascade = "all"` is useful for tasks that should deliberately run across same-ecosystem dependency chains, such as repo-specific release or publish flows.

## JavaScript Package Manager Detection

For JavaScript packages, Flux determines the package manager in this order:

1. `package.json` `packageManager`
2. lockfiles in the package directory or its ancestors
3. fallback to `npm`

Recognized lockfiles:

- `pnpm-lock.yaml`
- `yarn.lock`
- `bun.lock`
- `bun.lockb`
- `package-lock.json`

This affects task resolution and display labels.

Examples:

- JS package with pnpm uses the `pnpm` variant if present
- JS package with Yarn uses the `yarn` variant if present
- output labels show `[pnpm]`, `[yarn]`, `[bun]`, or `[npm]`

## Package Opt-In

Packages decide which logical tasks they participate in through native manifest metadata.

Simple opt-in still works:

- `tasks = ["build", "test"]`

But tasks can also be declared in a richer form with per-task variables.

### Cargo opt-in

```toml
[package.metadata.flux]
tasks = ["build", "test"]
```

With task variables:

```toml
[package.metadata.flux.tasks.build.variables]
profile = "release"
target = "wasm32-unknown-unknown"
```

### `package.json` opt-in

```json
{
  "name": "@repo/web",
  "flux": {
    "tasks": ["build", "lint"]
  }
}
```

With task variables:

```json
{
  "name": "@repo/web",
  "flux": {
    "tasks": {
      "build": {
        "variables": {
          "mode": "production"
        }
      }
    }
  }
}
```

### `pyproject.toml` opt-in

```toml
[tool.flux]
tasks = ["test"]
```

With task variables:

```toml
[tool.flux.tasks.build.variables]
mode = "release"
```

### Task variables

Package-level task opt-in can provide task-specific variables. Flux interpolates those variables into the task command from `flux.toml`.

Use `${name}` in task command parts:

```toml
[tasks.build]
npm = ["npm", "run", "build:${mode}"]
```

If a package opts into `build` with:

```json
{
  "flux": {
    "tasks": {
      "build": {
        "variables": {
          "mode": "production"
        }
      }
    }
  }
}
```

then Flux resolves:

```text
npm run build:production
```

There are two ways missing variables are caught:

- if the task declares `variables = ["mode"]`, Flux errors as soon as a package opts into that task without providing `mode`
- if a command references `${mode}`, Flux also errors during interpolation if `mode` is missing

Simple task-list opt-in is still fine when no task variables are needed. Use the richer task-map form only for packages that need per-task overrides.

### JavaScript task participation

Flux does not treat `package.json` scripts as explicit task opt-ins.

JavaScript packages participate in Flux tasks only when:

- they opt in through `flux.tasks`
- the task becomes available through `autoapply`
- the package is reached through bridge or cascade rules that allow that task

The `scripts` section still matters for your package manager's own behavior, but it does not make a package a Flux entrypoint by itself.

## Bridge Definitions

Bridges are declared at the package level in native manifests.

They represent cross-ecosystem dependencies that Flux must orchestrate manually.

### Cargo bridges

```toml
[package.metadata.flux]
bridges = ["js:@repo/ui", "uv:codegen"]
```

### `package.json` bridges

```json
{
  "name": "@repo/web",
  "flux": {
    "bridges": ["cargo:myko-rs"]
  }
}
```

### `pyproject.toml` bridges

```toml
[tool.flux]
bridges = ["cargo:core-types"]
```

## Scoped Bridge Syntax

Bridge targets can be written as:

- `cargo:<name>`
- `js:<name>`
- `uv:<name>`
- `cmake:<name>`

Examples:

- `cargo:myko-rs`
- `js:@rship/ui`
- `uv:shared-lib`

Unscoped bridge names still work:

```toml
bridges = ["codegen"]
```

But unscoped names are only safe when that package name is unique across the whole repo. If the same name exists in multiple ecosystems, Flux raises an ambiguity error.

Scoped bridges are recommended.

## Planning Semantics

This is the most important rule set in Flux.

### 1. Entry points are opt-in

Explicit opt-ins choose task entrypoints. If a task sets `autoapply = "all"`
and no package explicitly opts in, Flux instead seeds every compatible package.
Otherwise, Flux does not automatically run the task on every package.

### 2. Native dependencies do not imply same-task execution

If Cargo, npm, or uv already know how to build their own native dependency graph, Flux does not manually schedule the same task on every native dependency.

Example:

- Rust crate `a` depends on crate `b`
- crate `b` depends on crate `c`
- `a` opts into `build`

Flux schedules `a:build`, not `b:build` and `c:build`.

Cargo itself is expected to handle those native build relationships.

### 2a. Tasks can choose how far they cascade

If a task sets `cascade = "all"` in `flux.toml`, Flux may schedule that same task on native internal dependencies, but only when the task is also allowed to inherit there by `autoapply`.

Example:

- crate `a` depends on `b`
- `b` depends on `c`
- task `publish` sets `autoapply = "inherit"`
- task `publish` has `cascade = "all"`
- `a` opts into `publish`

Flux schedules:

- `c:publish`
- `b:publish`
- `a:publish`

### 3. Native dependencies are still traversed to find bridges

Flux walks native dependency chains while looking for bridge declarations.

Example:

- `a -> b -> c` are Cargo dependencies
- crate `c` has `bridges = ["js:d"]`
- `a` opts into `build`

Flux finds the bridge through `c` and schedules `d:build` before `a:build`.

### 4. Bridges carry the same task name

Bridges are not task-specific.

If Flux is planning `build`, a bridge means "run `build` on that bridged package too."

If Flux is planning `test`, the same bridge means "run `test` on that bridged package too."

### 5. Task dependencies run on the same package first

If a task declares `depends_on = ["test"]`, then every `pkg:build` node depends on `pkg:test`.

That applies anywhere the task appears:

- direct task entrypoints
- native cascaded packages
- bridged packages

If the dependency task sets `cascade = "none"`, Flux does not inherit that task onto other packages at all. It only runs on packages that explicitly opt into that task themselves.

### 6. Bridge targets follow `autoapply` and `cascade`

Bridges do not bypass task availability rules.

A bridged package gets task `X` when either:

- the package explicitly opts into `X`
- `X` sets `autoapply = "inherit"` or `autoapply = "all"`, and `cascade` is not `"none"`

This keeps bridge behavior predictable:

- `autoapply = "none"` means only explicit opt-ins can receive the task
- `cascade = "none"` means the task never spreads to other packages, even across bridges
- `cascade = "bridge-only"` means the task may cross bridges, but not same-ecosystem dependency chains
- `cascade = "all"` means the task may cross bridges and also run on same-ecosystem dependencies when `autoapply` allows inheritance

## Examples

### Example 1: simple mixed repo

`flux.toml`:

```toml
[tasks.build]
autoapply = "inherit"
cargo = ["cargo", "build"]
pnpm = ["pnpm", "build"]
uv = ["uv", "run", "python", "-m", "build"]
```

Rust crate:

```toml
[package]
name = "myko-rs"
version = "0.1.0"
```

JavaScript package:

```json
{
  "name": "@rship/ui",
  "scripts": {
    "build": "vite build"
  },
  "flux": {
    "tasks": ["build"],
    "bridges": ["cargo:myko-rs"]
  }
}
```

If `@rship/ui` is an entrypoint for `build`, Flux will plan:

```text
@rship/ui:build [pnpm]
`-- myko-rs:build [cargo]
```

### Example 2: bridge discovered through native deps

Imagine:

- Cargo crate `a` depends on `b`
- `b` depends on `c`
- `c` bridges to JS package `d`
- `a` opts into `build`

Flux will plan:

```text
a:build [cargo]
`-- d:build [npm]
```

It will not separately schedule `b:build` or `c:build`.

## Output

### `graph`

`graph` shows package relationships at the workspace topology level.

Example shape:

```text
service [cargo] service/Cargo.toml
`-- shared [cargo] shared/Cargo.toml
```

### `plan build`

`plan build` shows the task plan.

Example shape:

```text
app:build [cargo]
`-- @repo/ui:build [pnpm] {mode=production}
```

For JS packages, the label uses the detected package manager instead of the generic `js` ecosystem.

## Plugin Architecture

Workspace support is implemented as ecosystem plugins.

Current built-in plugins:

- Cargo plugin
- JS plugin
- uv plugin

The shared core handles:

- package normalization
- common package metadata
- internal dependency linking
- graph building
- task planning
- process lifecycle, exit status and stdout capture
- snapshot path validation, archive integrity, transport and disk-space admission

Each plugin owns:

- workspace discovery
- native manifest parsing
- task opt-in extraction
- bridge extraction
- native dependency extraction
- ecosystem-specific metadata like JS package-manager detection
- ecosystem-specific execution shaping such as workspace batching
- optional invocation preparation and stdout protocol observation
- optional runtime adapters, build-cache compatibility keys and snapshot selection

`ManifestPlugin` exposes optional execution and cache capabilities alongside its
manifest discovery/parsing contract. The shared runner passes structured
invocations to providers; a provider can decline unsupported commands. A prepared
invocation supplies a command and an observer, while the runner owns spawning,
waiting, user output and capture. Observer finalization runs only after success;
metadata failures are diagnostic and do not fail successful tasks. Shell commands
bypass observation. A provider can also supply failure rules for a structured
command, which the runner applies beside the task's `retry_when` and `done_when`;
see [Plugin Failure Rules](#plugin-failure-rules).

Snapshot policies prepare before file enumeration so providers can acquire
coordination guards. Their selection is bounded to enumerated files, and the
selection object stays alive until upload completes. Cargo fingerprints, package
identities, compiler receipts and profile locks live under the Cargo plugin;
archive storage has no knowledge of those formats. Adding another provider does
not require language checks in the runner or storage.

## Current Limitations

Current known boundaries:

- `run` executes one execution unit at a time; parallel execution is not implemented yet
- workspace batching is currently implemented only for Cargo task commands
- bridge targets resolve by package identity, not by filesystem path
- bridge syntax supports ecosystem scoping, but not more advanced selectors
- inherited task availability is controlled by `autoapply` and `cascade`, so repo config needs to describe which tasks may spread
- uv does not have a native task system, so Python task participation is driven by Flux metadata and `flux.toml`

## Suggested Repo Setup

For a mixed repo, a good starting pattern is:

1. Define logical tasks once in `flux.toml`
2. Opt in only true task entrypoints in native manifests
3. Add bridges only where work must cross ecosystems
4. Prefer scoped bridges like `cargo:myko-rs`

That keeps Flux focused on orchestration rather than replacing each ecosystem's native build behavior.
