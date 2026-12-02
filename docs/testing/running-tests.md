# Running Tests

Attune has pure unit tests, template-cloned PostgreSQL tests, broker/service tests, and full Docker E2E tests. Do not infer infrastructure independence from a Rust target's location or from `--lib`.

## Choosing validation scope

Follow the [validation rule](../../AGENTS.md#critical-guardrails-read-first):
non-`main` checkpoints and draft PRs may contain disclosed incomplete or failing
work. Use scoped validation during development; complete applicable checks and
artifacts before declaring work ready to merge. Early review does not require
merge readiness.

**Work in progress** means changes are saved or available for review while
implementation, applicable completion requirements, or required checks remain
outstanding. **Ready to merge** means those requirements are complete, regressions
introduced by the changes are resolved, and applicable required CI has passed.

Before merging to or committing directly on `main`, all applicable required CI
checks in `.github/workflows/` must pass for the PR head or merge candidate
required by branch protection and merge-queue rules, or the exact state of a
direct commit. Local result reuse does not waive this gate.

Choose tests from the diff and affected consumers, not just the files edited.
The following are starting points; combine rows when a change spans areas and
broaden coverage when risk or failures warrant it.

| Change | Relevant validation before merge readiness |
| --- | --- |
| Documentation only | `git diff --check`; review links, examples, and instruction consistency. Application tests are unnecessary unless executable content or behavior also changes. |
| Isolated Rust crate | Rust formatting, `cargo check -p <package> --all-targets`, relevant Clippy checks, and focused tests. Include repository/API tests when behavior crosses those boundaries. |
| Shared Rust code, workspace configuration, or dependencies | `cargo check --all-targets --workspace`, relevant formatting/Clippy checks, and tests for affected consumers. |
| Web UI | From `web/`, run focused tests with `npm test -- <test-file>`, plus `npm run format:check`, `npm run lint`, and `npm run typecheck`; add contract checks or a build when affected. |
| API contracts or platform/API versions | Relevant API and consumer tests; complete [generated API client validation](../../AGENTS.md#generated-api-client-validation). |
| Schema or repository queries | Migration and relevant repository/integration tests on owned disposable PostgreSQL; complete [schema validation](../../AGENTS.md#schema-validation) and include resulting metadata changes when applicable. |
| Authentication, permissions, or cross-service behavior | Relevant security/authorization and integration/E2E cases across affected boundaries, including rejection paths; isolated unit tests alone are insufficient. |
| Executable scripts or deployment/test configuration | Applicable syntax, unit, and smoke/integration checks for the changed execution path; these are not documentation-only changes. |

Cargo tests may need external services even with `--lib`. Follow the run identity,
concurrency, and owned-infrastructure procedures below. For scoped Docker runs,
use the existing runner's `--crate`, `--test`, or `--filter` controls.

### Reusing results and handling failures

Reuse a check only when subsequent changes cannot affect its result. Record the
tested commit SHA, any uncommitted changes present during the run (for example,
a saved diff), the command and result, and why reuse remains valid. A prose-only
edit can preserve code-test evidence; shared library, dependency, configuration,
fixture, or relevant environment changes require rerunning affected checks and
consumer coverage. When the impact is uncertain, rerun. Reused local evidence
does not replace required CI on the PR head or merge candidate.

Fix regressions introduced by the task before declaring merge readiness. If a
failure appears unrelated, record evidence such as an existing CI failure or a
reproduction on the base revision with equivalent prerequisites. Without that
evidence, report the cause as unresolved. Do not silently expand the task to fix
unrelated failures or label them passed. Required CI failures still block merge,
even when they predate the task.

Unavailable local infrastructure may be disclosed and validation obtained in CI
through an authorized non-`main` push. Pending or blocked checks remain gaps until
results arrive. Follow the completion requirements for
[schema validation](../../AGENTS.md#schema-validation),
[generated API clients](../../AGENTS.md#generated-api-client-validation), and
[warning cleanup](../../AGENTS.md#zero-warnings-policy). Other safety and
resource-ownership rules still apply during work in progress.

### Validation handoff

Use this compact format in the handoff or PR description; no separate report file
is required:

```text
Status: work in progress / ready to merge
Validation: commands and results, tested revision and any uncommitted changes;
            why the selected scope is appropriate; rationale for reused results
Gaps: known failures (with baseline evidence if unrelated), blocked/unrun checks,
      pending CI, and remaining work; or none
```

Use “work in progress” while applicable completion requirements or required checks
remain outstanding. Update the report as results arrive so a reviewer or another
agent can distinguish saved progress from merge readiness.

## Fast local checks

### Final CI gate

The `CI` workflow reports `CI Gate` on push and pull-request runs. It waits for
every job, requires path detection to succeed, and rejects failed blocking jobs,
cancelled jobs, missing results, and unexpected skips. Path-filtered jobs may skip
when their owning change flag is false. Web and security advisory failures remain
warnings. Cargo Deny steps also report warnings on PRs that leave Cargo manifests,
lockfiles, Cargo configuration, and `deny.toml` unchanged. Cargo Deny failures
block PRs that change those inputs and block runs on `main`.

Manual runs report `CI Gate (manual)` because their input flags can disable
checks. They must not satisfy a required `CI Gate` check. The manual release
configuration checks still run regardless of those flags.

Run `python3 scripts/test_ci_gate.py` for offline gate and workflow-selection
regressions (requires PyYAML). When adding CI jobs or changing conditions, update
the gate's dependencies and selection policy together. Required-check settings
are a separate rollout after the gate has been exercised in GitHub; this change
does not enable branch rules or add merge-queue support.
The gate covers this workflow's jobs, not checks from separate workflows such as
Windows CLI, CLI credentials, or pack-format golden vectors.

### Measuring Rust CI performance

`Build Rust tests` compiles the all-features workspace test targets and their
companion binaries, uploads the Cargo timings
report and an archive of executables, and runs doctests with Cargo. Two
`Tests` shards then download that archive and run disjoint sets of whole test
executables, each with its own database and broker. The runner assigns longer
executables first using recorded wall times and prints new timings on each run.
Shard 1 runs the explicit ignored S3 checks. Shard 2 runs the completion broker
checks in owned RabbitMQ vhosts.
`Native core tests` runs independently. Examples stay covered by all-targets
Clippy and any dedicated example steps.

To retry a shard, use **Re-run job** on that shard in GitHub Actions. The shard
downloads the exact artifact ID published by the successful build in the
original run. The archive is available for seven days. After it expires, rerun
the whole workflow to rebuild the archive.

Compare the compile, test, and native job durations for cold and warm runs of
the same revision. The compiler-cache post step reports hits, misses, and cache
errors. Set the repository Actions variable `CI_RUST_SCCACHE` to `false` for an
uncached control with the same test selection and build layout. Compare the
elapsed time to the gate as well as total runner time across the jobs.

### Common checks

```bash
cargo fmt --all -- --check
cargo check --all-targets --workspace
(cd web && npm test)
cargo test --manifest-path crates/core-actions/Cargo.toml --locked -- --test-threads=4
bash scripts/test-test-isolation-guards.sh
```

Run crate tests with Cargo or the existing Make targets:

```bash
make test-common
make test-api
make test-executor
make test-worker
make test-sensor
make test-cli
```

Database-backed Rust tests run normally and require stock PostgreSQL 16 or newer.
The six deferred deployment cases are a documented scope exception, not
external-service tests. See [Supported deployment scope](supported-deployment-scope.md)
for their exact identities, supported replacements, and explicit rerun command.
Default and all-features checks must report them as deferred, not passed.
Compose and CI default to PostgreSQL 18. No TimescaleDB extension or preload is
required. Use a disposable cluster and follow
[PostgreSQL-only deployment](../deployment/postgresql-only.md) for fresh-install and reset decisions.

```bash
ATTUNE_TEST_RUN_ID=local1 \
  cargo test -p attune-common --test test_database_lifecycle_tests -- \
  --test-threads=4
```

`ATTUNE_TEST_RUN_ID` must be 1–20 lowercase ASCII letters/digits, optionally with non-leading `-`. It makes database clones and the migration template attributable to one invocation, for example `attune_db_local1_<uuid>` and `attune_tpl_local1_<migration-hash>`.

## CLI startup without a server

```bash
cargo build --locked -p attune-cli --bins
python3 scripts/test_cli_startup.py --bin-dir target/debug
```

Run this against the unoptimized debug binaries, not only binaries built by
`cargo test`, which uses the optimized test profile. The script checks version,
help, local build information, nested command help, and completion scripts with
an isolated empty home and no API credentials. On Linux, child processes use a
1 MiB main-thread stack to reproduce Windows startup limits. On Windows, the
native stack limit is unchanged. The Windows CLI workflow runs the same script.

## Docker-owned integration runs

For memory-limited owned hosts, the full-stack runner supports
`ATTUNE_E2E_SERIAL_BUILD=1 ATTUNE_E2E_CARGO_BUILD_JOBS=1`. It builds each
service in a separate foreground Compose invocation, and the Cargo job budget
also covers bootstrap tool installation. This changes build concurrency only;
normal test selection, ownership and teardown still apply. For example:

```bash
ATTUNE_E2E_SERIAL_BUILD=1 ATTUNE_E2E_CARGO_BUILD_JOBS=1 \
  bash scripts/run-integration-tests.sh --tier 1 -x
```

### Private pack-source authentication

The normal API suite includes managed-index HTTPS Git installation and
authenticated Git-to-archive fallback, plus synchronized source-header rotation,
preservation, and removal tests. Run these against an owned test database:

```bash
ATTUNE_TEST_RUN_ID=source-auth1 cargo test -p attune-api --test pack_registry_tests source_auth:: -- --test-threads=4
ATTUNE_TEST_RUN_ID=source-races1 cargo test -p attune-api --test pack_registry_tests source_header_races:: -- --test-threads=4
```

The HTTPS cases run on Unix and require Git, Python 3, `/bin/sh`, and IPv4/IPv6
loopback. Each test starts private HTTPS origins and a fresh test subprocess
with an isolated CA bundle. A test-only Git launcher supplies that CA to the
real Git process and records its arguments; it does not supply credentials or
disable certificate verification. No host trust stores or process-global
environments are changed. The PostgreSQL tests observe actual advisory-lock
waiters to order requests, rather than using fixed sleeps. These tests are not
ignored and run in the standard CI API suite and Docker Rust-test image.

### Runner commands

Use the runner scripts rather than raw Compose. They generate or require explicit run identities, refuse existing project resources before startup/build, remove only stacks they started, and do not publish fixed host ports.

```bash
# Rust integration tests against an owned PostgreSQL project
bash scripts/run-rust-integration-tests.sh --crate common
bash scripts/run-rust-integration-tests.sh --crate api --filter test_name
bash scripts/run-rust-integration-tests.sh --test action_repository_tests

# Full service stack plus Python E2E
bash scripts/run-integration-tests.sh --tier 1
bash scripts/run-integration-tests.sh --tier 3 -k websocket
```

Useful controls:

```bash
# Keep an owned stack for inspection
ATTUNE_E2E_RUN_ID=debug1 ATTUNE_E2E_PROJECT_NAME=attune-debug1 \
  bash scripts/run-integration-tests.sh --no-teardown --tier 1

# Attach without claiming teardown; an explicit disposable project is mandatory
ATTUNE_E2E_RUN_ID=debug-attach ATTUNE_E2E_PROJECT_NAME=attune-debug1 \
  bash scripts/run-integration-tests.sh --no-startup --no-build --tier 1

# Database-backed tests require at least four libtest threads
ATTUNE_RUST_TEST_THREADS=4 \
  bash scripts/run-rust-integration-tests.sh --crate common

# Target one executable at a larger candidate budget
ATTUNE_RUST_TEST_THREADS=8 \
  bash scripts/run-rust-integration-tests.sh --test action_repository_tests

# Collect the standard three-cold/five-warm common-crate baseline
bash scripts/benchmark-rust-integration-tests.sh \
  /tmp/attune-rust-integration-benchmark.tsv
```

The full-stack runner defaults to accelerated cache-retention settings, including
a two-second retention interval. For isolated performance measurements, set
`ATTUNE_E2E_RETENTION_PROFILE=default` to retain deployment settings. Do not use
that profile as a substitute for cache lifecycle correctness coverage. The worker
lifecycle collector records actual persisted settings and maintenance deadlines;
`ATTUNE_WORKER_BENCHMARK_IDLE_SECONDS` and
`ATTUNE_WORKER_BENCHMARK_SETTLE_SECONDS` select observation/settling windows
(default 60 seconds each). Use identical settings, windows, replicas, output
checks and capture budgets for a baseline/treatment comparison. An accelerated
idle rate is not a normal-deployment idle rate.

The Rust image uses a small runtime stage and stores stripped test executables, not the Rust toolchain or Cargo's incremental directory. Its `inventory.tsv` is the exact runnable-test fingerprint. A normal runtime invocation executes those binaries directly and does not compile. Changes limited to the entrypoint or other runtime Docker fixtures do not invalidate the workspace compile layer.

The full-stack runner starts the API and test identity before core-pack
publication. If no `ATTUNE_BOOTSTRAP_TOKEN` is supplied, it creates an owned
integration token through the authenticated API. The token stays in a mode-0600
file inside a private, Docker-shared `.scratch/e2e-bootstrap-*` directory. It is
never printed. The runner revokes it after worker admission, or during cleanup
if startup fails, and checks that `/auth/token-login` rejects the raw revoked
credential with HTTP 401.
It removes the private files on exit, including with
`--no-teardown`. If revocation fails, the runner exits nonzero, deletes the secret
file, and retains the private non-secret `credential.json` descriptor for a
retry. It reports that descriptor's path. A caller-supplied bootstrap token is
not revoked by the runner.
This setup does not enable managed execution credentials or change normal
deployment authentication. Attach mode does not provision credentials or mutate
the existing stack.

Offline bootstrap credential checks:

```bash
python3 -m unittest discover -s tests/unit -p 'test_e2e_bootstrap.py' -v
```

The Docker lane intentionally uses libtest rather than cargo-nextest. An earlier 0.9.145 prototype matched the then-ignored database-test identities but was 7.2% slower by median test time across three equal 591-test common-crate samples. The stock nextest archive was also larger than the complete runtime image. See [Test concurrency reliability](../plans/test-concurrency-reliability.md#cargo-nextest-scheduler-investigation) for the coverage map and measurements.

The database/broker lane excludes tests that declare additional API, S3, installed-CLI, or high-load prerequisites. Those identities remain in the image and in their owning CI/E2E lanes; they are not silently discovered or conditionally skipped. To run them after provisioning every prerequisite:

```bash
ATTUNE_RUST_INCLUDE_EXTERNAL=1 \
  bash scripts/run-rust-integration-tests.sh --no-build
```

External mode includes SSE tests requiring a live API, runtime-log/S3 tests requiring the owned RustFS harness and `ATTUNE_TEST_S3_*` credentials, the installed-CLI profile test, and explicit high-concurrency stress tests.

For the versioned S3 correctness suite, including artifact preview across API replicas, follow [Runtime log verification](../deployment/runtime-log-verification.md#run-the-correctness-suite). Host database setup uses `make db-test-setup` and requires `psql` and `sqlx`. Set both `TEST_DB_ADMIN_URL` and `TEST_DB_URL` to your disposable PostgreSQL cluster. Direct Cargo runs use `ATTUNE__DATABASE__URL` for the test database connection.

Docker Desktop must share the checkout path with its VM. Unshared external mounts
can produce denied or empty migration/pack bind mounts. Either explicitly share
the path, or run from an owned source snapshot in an already shared directory.
Verify snapshot hashes against the worktree, retain run evidence, and remove only
that snapshot and its owned test resources. Do not change Docker preferences
automatically. A startup mount failure is not a test failure or a passing run.

## Managed-queue acceptance on owned services

Run the host acceptance lane with exact-source API, executor, worker and notifier
binaries and disposable PostgreSQL and RabbitMQ instances. Give RabbitMQ a
dedicated empty vhost and test login. The PostgreSQL DBA connection must be able
to create and drop the fixture's uniquely named database and roles. The runner
starts the four services, installs the candidate observation transport in its
fresh database, verifies the SQLx ledger, and stages and activates an exact
generation through the offline receipt functions. Runtime logins are distinct
and use an explicit test grant set. Each service must publish its own observation
before any positive queue case runs.

In a Python 3.11+ environment, install `tests/requirements.txt` and `argon2-cffi`.
Load `TEST_DB_ADMIN_URL` and `ATTUNE_TEST_RABBITMQ_URL` from the disposable
services' private test configuration. Use a private evidence directory.

```bash
cargo build -p attune-api -p attune-executor -p attune-worker -p attune-notifier \
  --bin attune-api --bin attune-executor --bin attune-worker --bin attune-notifier \
  --profile test -j4
python scripts/run-managed-queue-e2e.py --binaries target/debug --evidence-dir "$OWNED_EVIDENCE_DIR"
```

The lane covers pack publication through worker and native workflow
acknowledgement, business-owned encrypted input with enqueue-only contributors,
and the existing ad hoc path. It then stops its notifier and checks that both
single and bulk submissions are rejected without committed work. The runner
joins its processes and verifies removal of its exact database and roles. The
test result establishes host behavior with the explicit role-separated fixture.
Compose and Kubernetes deployment profiles require their own validation.

Build the `attune-sensor` binary with the same profile and add `--sensor` to run
the managed sensor and rule acceptance case. This uses Bubblewrap and API
artifact transport on the sensor and worker. It checks generation stability
across lifecycle reconciliations, exactly one replacement after a live config
or release change, and completed actions from released-rule events. When Node.js
22 is available as `node` and `node22` is absent on the service path, it repeats
the case with a Node.js sensor.

The default runner leaves `RUST_MIN_STACK` unset. An explicit
`--runtime-stack-bytes` run records a diagnostic override in the runner output.

## Delegated execution authority acceptance

Build production service binaries, then run the owned system-Key scenario:

```bash
cargo build -p attune-api -p attune-executor -p attune-worker \
  --bin attune-api --bin attune-executor --bin attune-worker
python3 scripts/test-execution-authority.py \
  --output .scratch/attune-authority-acceptance-unique
```

The output directory must not exist. Docker, OpenSSL, Python `requests` and PyYAML are
required. The runner owns PostgreSQL 18, RabbitMQ, random host ports, filesystem
roots and production API/executor/worker processes, and awaits their teardown.
It records source/binary hashes and the check inventory in the output directory.
By default the runner leaves `RUST_MIN_STACK` unset, exercising the service
runtime defaults. `--runtime-stack-bytes` is an explicit diagnostic override,
recorded in the result; a configured run alone does not certify the defaults.
Repeat with release binaries using `cargo build --release` and
`--bin-dir target/release` to cover the production build profile. Keep binary
snapshots and other large artifacts under `.scratch/`, outside `/tmp` tmpfs.

For a container runtime check, supply compatible Linux release binaries with
`--bin-dir <directory> --service-image python:3.12-bookworm`. The runner pins
and records the image ID, mounts its owned evidence directory and supplied
binaries, and starts the services on an owned Docker network. Pack, runtime,
artifact and blob data use run-owned named volumes, matching production. The runner
exports completed artifact logs for its plaintext checks and removes the volumes
after stopping the services. Virtualized host bind shares can reject copying
read-only release files with `EXDEV`/`EACCES`; they are not the data-volume lane. To exercise the
production injected agent, place a symlink named `attune-worker` to the built
`attune-agent` in that directory; the resolved binary path and hash are recorded.
Match the production targets: API/executor use GNU/glibc binaries compatible with
the runtime image (Bookworm provides glibc 2.36), and the injected agent uses musl.
The image must not override `RUST_MIN_STACK` for a default-stack run.

The action reads an encrypted **system-owned** Key through a pack-defined,
explicitly selected narrow grant covered by the requester. Negative cases cover
an unrelated system Key, missing selection, read without decrypt, use without
plaintext, execute-only callers, terminal credentials, closed attempts during
status lag and incompatible workers.
An approved use-only signing case remains separate from raw read/decrypt.
Assertions include encrypted logs/results and disclosure denials, workflow retry,
native workflow `output_map` queues with public and protected acknowledgements,
ad hoc execution, attributed queue dispatch, rejection of recorded-only queue
sponsorship, and tokenless stdin/completion. Recorded readiness stays disabled.
The focused `execution_admission_tests` filter `authority_` additionally exercises
persisted selection, missing/revoked admission, stale attempts, child ceilings,
disclosure/closure fencing and the coordinated populated-database cutover described
in [PostgreSQL deployment](../deployment/postgresql-only.md#execution-authority-cutover).
These scoped tests do not replace the broader authorization/service CI gate.

The owned authority runner includes a managed two-step workflow under the narrow
requester. A failed first attempt retries, then its successor receives a synthetic
secret from the parent and completes. It checks the explicit delegated selections,
immutable executable pins and exactly one committed successor. Keep the default
runtime stack for acceptance; a diagnostic `--runtime-stack-bytes` run does not
certify that the default stack works.
Use `--workflow-child-inputs-only` to run just this successor/retry/secret-input
scenario. Its result records that narrower scope; it does not certify the
runner's separate disclosure, signing, rule and queue cases. Synthetic readers
declare protected output fields/channels explicitly; API authority and input
secrets do not substitute for output classification.

The normal executor scheduler suite covers managed/ad-hoc input reopening,
deferred owners, reused Requested children and denied authority/lineage. The
additional `managed_delegated_advancement_distinguishes_rejection_rollback_and_publication_recovery`
test requires an owned PostgreSQL database and the owned RabbitMQ vhost
`workflow-child-inputs`. With `ATTUNE_TEST_CACHE_BROKER_URL` set to that broker's
base URL, run it explicitly with `--ignored --nocapture --test-threads=4` and a
unique `ATTUNE_TEST_RUN_ID`. Its real transaction owner distinguishes a terminal
precommit rejection, a rolled-back database failure and a postcommit publication
failure. Await broker/database teardown; its default ignored count is not passing
coverage.

## Concurrency policy

- Default database/service integration concurrency is **4**. The Make, Docker, benchmark, and CI entry points reject lower values.
- The full template-cloned common lane is certified at **4** threads. After the migration fixture optimization, three warm samples had a 335.865-second median and passed the predeclared 393-second adoption target. Representative action, execution, and cache repository binaries have passed at **8** threads.
- `action_repository_tests` is the first explicit hybrid rollback-isolated binary. The Docker runner gives it one migrated database per executable, 18 tests create runtime-local pools and transactions, and the two timestamp-update tests retain physical clones. Its 20 tests passed in 4.24 seconds serially, 3.25 seconds at four threads, and 2.68 seconds at eight threads while preserving individual test identities.
- `migration_tests` uses one runner-owned migrated database for 19 read-only tests and 11 rollback-isolated tests. Five DDL, committed-state, or cross-connection tests retain physical clones, and six migration-history tests retain fresh databases. Its 41 selected identities passed with medians of 24.714 seconds at one thread and 27.325 seconds at four threads, compared with the previous 104.09-second four-thread median.
- Pure Rust and Vitest suites may use their native defaults.
- Test executables still run sequentially. Notification, retention, service-restart, broker topology, and load tests keep exclusive external resources while libtest runs eligible tests with at least four threads. The migration executable uses four libtest threads but remains exclusive from other executables because concurrent database DDL caused a measured regression.
- Use unique run IDs for overlapping invocations. Never share a mutable Compose project, schema prefix, RabbitMQ vhost, filesystem root, or host port.

The migration-per-schema runner was retired after the full serial suite exceeded 3.5 hours. On the measured 4-vCPU/16-GiB Rancher Desktop host, a fully migrated template took 10.26 seconds once and physical clones took 172–261 ms (178 ms median). Two warm lifecycle tests fell from 16.12 seconds to 0.72 seconds. The common crate's 626 selected tests took 341 seconds serially and 208 seconds at four threads, with zero clone leaks; both runs exposed the same independently owned S3 prerequisite failure rather than hiding it.

On Docker Desktop with 8 CPUs and 16 GiB allocated, the same common-crate lane passed in 685 seconds serially and 424 seconds at four threads, a 38% reduction. A later repeated four-thread baseline selected 625 tests from the 938-test inventory in every run. Three fresh-stack samples had a 487.427-second total median and 434.644–524.603-second range. Five retained-stack samples had a 436.721-second total median and 431.328–440.155-second range. All samples passed and left zero run-owned clones, sessions, and schemas before teardown. Peak run-owned PostgreSQL sessions ranged from 11 to 15. The fresh-migration binary remained included and took 168 seconds serially and 102 seconds at four threads. Ten warm three-test lifecycle runs took 1.79–2.39 seconds inside the test binary and left zero clones and sessions before janitor recovery.

The initial common-lane pilot used selected-test fingerprint `fb6cb3ce8b72430eb2fcddd0c67aef7a76a8a7e747a705a44cc371b10b1b223f`. One thread had a 599.152-second warm median. Two threads had a 531.906-second warm median. Four threads had a 422.405-second warm median, which missed the 393-second target.

After the migration fixture optimization, three four-thread warm samples retained the same 625-test fingerprint and completed in 332.557, 354.038, and 335.865 seconds. The 335.865-second median passes the target. One fresh-stack sample completed in 358.932 seconds, below the earlier 446.831-second cold median. Peak sessions were 11–12, and every sample reported zero run-owned clone, migration-database, session, and schema leaks before teardown.

A later 1+3 executable-overlap prototype made the common lane slower at 456.911 seconds because `migration_tests` grew to 272.83 seconds under concurrent database DDL. The runner does not overlap executables. Fresh migration databases now include the run token in their names, and benchmark resource checks count their databases and sessions.

The timing samples above predate TimescaleDB removal and are historical
baselines, not PostgreSQL-only performance measurements. Current fixtures do
not start or stop TimescaleDB background workers. The historical multi-stage
image and executable-stripping measurements reduced image size from 5.07 GB
to 2.44 GB; ignored-test artifacts fell from 2.1 GB to 1.6 GB.

## Native partition and summary validation

### Artifact read query-growth checks

The artifact benchmark reuses the owned native PostgreSQL fixture and API test
context. It requires cached PostgreSQL images and the Rust toolchain, never accepts
an existing database, and refuses to overwrite an evidence directory.

```bash
python3 scripts/benchmark-artifact-reads.py --dry-run \
  --output /tmp/opencode/artifact-read-plan
python3 scripts/benchmark-artifact-reads.py --stage treatment --versions 16 18 \
  --with-key-usage-tests --output /tmp/opencode/artifact-read-treatment
# Explicit stress profile, kept out of routine query-growth tests
python3 scripts/benchmark-artifact-reads.py --stage treatment --versions 16 18 \
  --snapshot-source --with-key-usage-tests --with-notifier-tests --workload-profile \
  --output /tmp/opencode/artifact-read-workload
```

Choose unused output paths. A red baseline exits nonzero and retains evidence;
startup or compilation failures do not count as a reproduced performance bug.
The runner records source changes and cannot certify a run whose source changed.
Its statement-count/projection gates and actual repository-generated EXPLAIN plan
are not a browser/network TTFB measurement or p95 latency certification. See
[the implementation checkpoint](../plans/artifacts-postgresql-implementation.md#implementation-checkpoint)
for completed work and remaining measurements.

The selected-history foundation has focused real repository/API regressions:

```bash
bash scripts/run-rust-integration-tests.sh --test artifact_execution_summary_diagnostics_tests
bash scripts/run-rust-integration-tests.sh --test artifact_read_performance_tests --filter selected_history::
```

`explain_execution_summary_scan()` shares the execution-specific lateral selector's
query builder, including read context, filters, cursor, ordering and candidate
limit. A page of 20 is explained with candidate limit 21. Its report is a separate
repository-generated EXPLAIN, not proof of the SQLx cached prepared plan. Older
global-with-execution-filter EXPLAIN reports do not certify this lateral query.

`RetainedHistory` is a private, bounded test fixture. It admits one real release
and selected/probe executions, then grows inert historical read targets in
bounded transactions using genuine pinned executable/schema data and captured
artifact ownership. It does not clone runtime authority, receipts, signatures,
origins or credentials. Historical versions are metadata-only, while accepted
probes have tiny synthetic content. Its small integrity/rollback/selection tests
do not certify independently executed workloads, protected-log transport, body
capacity, or 100,000/604,800-row performance. Large opt-in profile/report wiring
and measured resource budgets remain a subsequent milestone.

The workload profile holds 64 event origins and graph depth constant while adding
1, 7, 30, and 90 populated daily event leaves, plus a retained source in DEFAULT.
These are added populated leaves. Fresh migrations may already have other daily
leaves, and the actual EXPLAIN relation list includes them.
It explains the real SQLx-prepared event statement after repeated execution and
probes 1/16/64/256-ID parameter sets without changing the runtime batch bound.
It also records routed reads and the repository lineage SELECT for 64 sources at
depth eight with shared and distinct ancestry. Lineage EXPLAIN statements are
separate from timing; event prepared-plan probes explain the cached SQLx statement.
It then runs reads alongside bounded execution deletion, DEFAULT repair/partition
expiry, audit writes, and hourly summary refresh. It drains the complete owned
expired execution cohort and records per-relation table/index/TOAST bytes, catalog
estimates and analyze/vacuum timestamps, WAL positions, sampled waits, and memory.

Request metrics separately record SQLx statements, pool acquisition time, handler
poll CPU, and execution-disclosure poll CPU. The CPU counters use Linux's thread
CPU clock only while each future is polled, excluding pending database time and
unrelated Tokio tasks. Non-Linux CPU counters are unavailable, not inferred from
wall time. Pool acquisition includes connection creation and health checks, not
only queue wait. Database wait samples between requests can miss short waits.

Artifact query-growth fixtures bypass authorization metadata caches through an
app-state-local setting. Every measured request includes real identity, role, and
permission reads; another test's cache invalidation or a five-second cache expiry
cannot change the fixture's query count. Production caching remains enabled by
default. A separate regression compares the bypass with the shared-cache path,
invalidates shared caches, and verifies fresh permission reads without invalidation.

Application-query budgets exclude only the exact discovery statements in the
pinned SQLx PostgreSQL driver and the exact pool session-initialization statement.
Other catalog queries, RBAC reads, and session changes still count. Raw statements
and infrastructure categories remain in every measurement. Paired acceptance
reports use application counts for the query ceiling and query-reduction gate,
while reporting raw totals and total-statement reduction separately. Elapsed time
and CPU measurements still include infrastructure costs.

`workload-summary.json` reports first-after-DDL and warm samples separately. It
does not claim a cold server or a baseline latency improvement. The report helpers
reject p95 comparisons with changed source, unequal workloads, errors,
cancellations, or fewer than 20 complete samples. Fixture capacity is not a
deployment retention forecast. Follow
[Artifact-read acceptance](../deployment/artifact-read-acceptance.md) for rollout
evidence and operator gates.

`--with-notifier-tests` runs the notifier library test executable on the same
run-owned server, not the binary's small URL-masking test target. Required library
test identities are checked before database setup; `--notifier-profile` also
requires its exact profile identity and generated report. Zero selected tests or
an absent report never certify notifier coverage.
Its database-only listener test is not ignored. It awaits channel registration,
creates a deterministic UNLISTEN/reconnect gap, keeps the downstream receiver
open, and proves that a missed durable artifact change is not replayed. A separate
test overflows the production broadcast/dispatch path. Browser tests verify the
reconciliation response to that missing-delivery contract without disconnecting
the socket context.

Use `--snapshot-source` when other work is changing the checkout. The runner copies
required build/test inputs into the unused evidence directory, verifies their
hashes, sets the recorded build revision explicitly, and pins copies of its test
executables with SHA-256 hashes. It does not create a Git worktree or copy local
credential files, build caches, or virtual environments. Required binary fixtures
remain included. A failed capture starts no database tests.

Frozen builds use a run-specific directory below `target/artifact-benchmarks/`,
also when `CARGO_TARGET_DIR` supplies the parent. This prevents concurrent builds
from another source copy replacing the executable before it is pinned. Workload
test names are checked before database setup, and missing reports fail the run.
Native partition correctness fixtures declare a 30-second operation deadline and
one-second lock deadline, rather than asserting that DDL completes within the
production default's one-second budget on an overloaded test host. Request query
and projection gates are unchanged. Docker removal commands have a separate
180-second bounded teardown budget.

In this mode, `source_unchanged` describes the tested source copy.
`live_source_changes_since_capture` separately reports later checkout changes. A
passing frozen run does not certify those newer changes or a deployed build. Keep
the source copy and executable manifest with the numeric evidence.

The separate cardinality profile measures two action-level logs across 1, 100,
and 1,000 retained executions. Retention is explicitly set to keep the fixture's
versions. It records first-after-authorization-cache-invalidation, 20 warm serial
requests, and 20 completed requests across four concurrent clients separately.
It also measures 2/20/100 attached artifacts with bounded pages and a 10 MiB
progress body excluded from summaries. Cache invalidation is not a cold database.

The historical `--paired-reference` gate is blocked after the selected-version
policy change: its aggregate-content reference no longer exercises equivalent
authorization work. Do not claim the old 90% query/70% warm-p95 reductions as new
selected-read acceptance. Add `--notifier-profile` for database-backed per-identity
delivery/SQL measurements. See
[the executable acceptance gates](../deployment/artifact-read-acceptance.md#executable-local-gates)
for scope, sample ordering, and failure rules. The serial route exists only in the
integration-test executable and is protected by `RequireAuth`.

Use stock PostgreSQL 16 and 18 for native-maintenance correctness checks. The
schema has daily RANGE parents for `event`, `execution_history`, and `audit_event`,
plus DEFAULT partitions. `worker_history` and `sensor_process_history` remain
ordinary tables. Test roles that exercise DDL need schema CREATE and effective
table-owner privileges. Production native maintenance does not require superuser
or database creation. The test fixture needs permission to create owned databases.

### Cache generation partition protocol gate

Cache generation partition storage is proposed separately from the daily RANGE
parents. Before enabling it, run the isolated SQL lock/DDL model:

```bash
python3 scripts/probe-cache-generation-partitions.py --versions 16 18 \
  --output /tmp/opencode/cache-partition-protocols.json
```

The probe uses cached images, unique owned containers/volumes, and non-superuser
table-owner SQL. It deliberately reproduces rejected row-before-parent lock
orders and expects SQLSTATE `40P01` for those cases. Parent-first protocols must
complete without deadlock; lock contention must roll back without releasing byte
usage. JSON records all failures and cleanup, and an existing output file is never
overwritten. It tests a SQL model, not the production executor or deployment-role
configuration. See [the implementation gates](../plans/cache-generation-partitioning.md).

The cache repository suite also contains a transaction-local entry-table shadow
that permits duplicate numeric IDs across generations, proving generation-aware
byte-bounded joins without changing the installed schema:

```bash
bash scripts/run-rust-integration-tests.sh --test cache_repository_tests
```

### Runtime partition and summary suites

Run focused database suites through the existing owned runner:

```bash
bash scripts/run-rust-integration-tests.sh --test native_partition_repository_tests
bash scripts/run-rust-integration-tests.sh --test native_summary_repository_tests
bash scripts/run-rust-integration-tests.sh --test native_producer_repository_tests
bash scripts/run-rust-integration-tests.sh --test analytics_repository_tests
bash scripts/run-rust-integration-tests.sh --test native_retention_api_tests
bash scripts/run-rust-integration-tests.sh --test dashboard_acceptance_tests
```

Direct Cargo invocations need the disposable database setup described above and
a different `ATTUNE_TEST_RUN_ID` for each invocation. Keep at least four threads.
For supervisor cadence, leader replacement, failure accounting, and stale-cache
metadata checks:

```bash
ATTUNE_TEST_RUN_ID=native-supervisor \
  cargo test -p attune-supervisor -- --nocapture --test-threads=4
ATTUNE_TEST_RUN_ID=native-stale-cache \
  cargo test -p attune-api stale_cache_does_not_claim_current_database_summary_coverage \
  -- --nocapture --test-threads=4
```

The SQL verifier provisions exclusively owned Docker servers from cached
`postgres:16-alpine` and `postgres:18-alpine` images. It applies the current fresh
migration baseline and checks DEFAULT repair, rollback, expiry, producer
invalidations, and the production boundary-delete SQL. Populated phase-1 conversion
and old migration-byte preservation are not pre-production delivery requirements:

```bash
python3 scripts/verify-native-partitions.py --versions 16 18 --brief \
  --output /tmp/opencode/native-partitions-check.json
python3 scripts/probe-postgresql-native-maintenance.py --protocols-only \
  --repeat 2 --summary --output /tmp/opencode/native-protocol-check.json
```

Use unused output paths. The verifier's optional `--rust-tests` runs its declared
migration, partition, fixture-lifecycle, and retention subset. It does not replace
the summary, analytics, API, or supervisor suites. The protocol runner records
rejected protocols as evidence. Its `passed` field is not a workload-performance
gate. See [SQL protocol evidence](../research/postgresql-native-maintenance-protocols.md).
For both real migration histories and fresh-install checksum, role, and rerun
checks, see [Native-install verification](../deployment/postgresql-native-install-verification.md).

### Counts and races to verify

- Whole-day repair keeps all rows parent-visible before and after commit.
  Oversized days stay in DEFAULT. Lock timeouts, statement deadlines, cancellation,
  and failed transactions leave no committed detached destination or query gap.
- Builders acknowledge only captured snapshot-visible invalidation IDs. Cover
  lower-ID late commits, pre-reserved IDs, capped acknowledgment, empty bootstrap
  hours, removed groups, and a waiting builder's serialization retry. Producers
  must commit while another builder holds its kind-state lock. An FK to that
  state is a rejected protocol.
- Transaction-owned marker reuse must check both full origin and actual tuple
  `xmin`. Test restored origin collisions, repeated writes, and savepoint rollback
  and release. Extra child-created markers are safe; lost invalidations are not.
- Derived refresh commits alone use local asynchronous commit. Kill and restart
  an owned server to verify coverage, summary replacement, and acknowledgments
  survive or disappear together. Raw rows and their notifications remain durable.
  Verify the connection's commit setting after success, error, and cancellation.
- Readers take source-parent locks before their snapshots. Compare all four
  summary kinds with raw oracles for clean coverage, dirty hours, ledger holes,
  current hours, partial ranges, null dimensions, and unavailable maintenance
  relations or privileges. Bad SQL must still fail rather than silently fall back.
- Verify old refs absent from the current catalog, nullable/`unknown` display
  dimensions, explicit ref scopes, pack-only catalog expansion, and unauthorized
  refs. Apply the same predicates in raw and summary modes. Identity-filtered
  small-cohort suppression must stay distinct from operator-global totals.
- Verify terminal retry attempts, creation counts, status transitions, and live
  execution volumes against their own metric definitions. Stale cached results
  must report `cache_rawfallback` with null coverage and watermark.
- Whole-leaf expiry removes summaries, coverage, and pending invalidations
  atomically. Boundary/DEFAULT row deletion invalidates only affected hours.
  Colliding leaf `ctid` values must not delete extra rows. Audit row totals count
  confirmed commits; partition drops use separate counters. Check lower-bound
  flags, exact API metadata counts, and partial progress after failure.
- Independent due times survive restart and leader replacement. A five-minute
  summary tick must not make hourly retention run every five minutes. Disabled
  or invalid native settings must preserve row-cleanup and remediation behavior.

### Workload profiles and pending gates

Keep the seven-day profile for an equal comparison with the phase 1 workload.
Also exercise the default retention horizons: 30 days of events and execution
history, and 90 days of audit records. Include ordinary worker/sensor history,
late writes to DEFAULT, missed partition ticks, raw fallback, dirty historical
hours, scoped reads, and the status/count checks above.

Measure the actual repository reader, builder, and retention paths. Preserve
equal rows, filters, durability settings, and concurrency when comparing results.
Capture raw-versus-summary correctness, warm query p95, raw-tail latency,
four-writer throughput and latency, invalidation overhead, summary catch-up,
parent lock acquisition/hold times, and expiry of equal complete cohorts. Record
storage, WAL, and dead tuples/autovacuum too.

Reporting-performance optimization is deferred. The completed historical phase-2
workload passed count checks but failed some latency and writer-overhead targets.
Those runs predate the current fresh-install baseline. The sub-10-ms summarized-read
target, 500-ms raw-query limit, 250-ms lock-acquisition limit, one-second parent
operation target, and at-most-10-percent writer-overhead gate are acceptance
targets, not passed measurements. Correctness tests and small SQL probes do not
establish those workload results. Existing timing samples earlier in this page
remain historical baselines.

## Cleanup and leak checks

Normal success must clean its own resources before any janitor runs. `TestDatabase::cleanup()` is the explicit async path; cleanup-on-drop is panic/partial-construction recovery.

Manual database/template cleanup is deliberately owner-scoped:

```bash
ATTUNE_TEST_RUN_ID=local1 \
DATABASE_URL=postgresql://attune:attune@localhost:5432/attune_test \
  bash scripts/cleanup-test-schemas.sh --force
```

Despite its historical filename, the utility removes exact run-owned database clones, the run template, and legacy schemas. It refuses broad prefixes, invalid/non-canonical run IDs, PostgreSQL errors, and no-progress batches. CI uses `scripts/ci-test-db-safety.sh` with the same ownership contract and fails if per-test clones existed before janitor recovery.

For Compose runs, inspect only resources with the invocation's `com.docker.compose.project` label. Never remove a neighboring developer or CI project's containers, volumes, networks, queues, rows, or files.

## Validation expectations

Before completing changes to test infrastructure:

1. Run focused tests that can fail for the changed behavior.
2. Repeat race-sensitive tests in varied order.
3. Check the required four-thread baseline and any higher candidate setting before adopting it.
4. Exercise normal teardown, partial setup failure, panic, cancellation, and held-resource paths.
5. Run two overlapping unique projects and preserve a dirty-neighbor sentinel.
6. Compare identical test inventories; do not credit skipped tests, hidden retries, or omitted setup.
7. Run `cargo check --all-targets --workspace` with zero warnings.

See [Template-cloned test databases](schema-per-test.md) and [Test concurrency reliability](../plans/test-concurrency-reliability.md).

## Staged object-log source fencing

The source prerequisite is documented in
[the durable close protocol](../plans/object-log-seal-claims.md). The object route now integrates prepare/verify/finalize; historical source-only
results below do not certify that integration. Run the new `split_route_` API
unit cases and storage `object_close::` cases on PG16 and PG18 as well.
On separately owned PG16 and PG18 servers initialized with the explicit owned
`make db-test-setup` URLs, run these targets with unique `ATTUNE_TEST_RUN_ID`
values and `ATTUNE__DATABASE__URL` pointing at that server:

```bash
cargo test -p attune-api --lib internal_files::tests:: -- --test-threads=4
cargo test -p attune-common --test sensor_workload_repository_tests -- staged_ --test-threads=4
cargo test -p attune-api --test sensor_log_tests -- --test-threads=4
cargo test -p attune-common --test execution_admission_tests -- staged_ --test-threads=4
cargo test -p attune-api --test recorded_execution_events_tests -- terminal_log_delivery_keeps_caps --test-threads=4
cargo test -p attune-api --test recorded_execution_events_tests -- encrypted_terminal_logs_require --test-threads=4
cargo test -p attune-api --test recorded_execution_events_tests -- worker_file_approval_expiry_after_source --test-threads=4
```

Build all selected executables before running timing-sensitive cases. Do not run
compilation alongside these database tests. The `staged_` execution-admission
filter also selects existing native staged-completion tests by module name.
The new lease wait case observes `pg_blocking_pids` before advancing beyond the
actual database deadline, and requires PermissionDenied after the target unlock.
These tests do not establish a connection-free verifier route, atomic final
publication, unknown-COMMIT reconciliation or provider PUT settlement.

The recorded approval-expiry case initializes and cleans an owned warm-up context
before starting its original 30-second clock, so cold migration-template creation
cannot consume the approval before the source/target barrier exists. No expiry or
observation budget is extended. Keep this setup distinction when running it alone.
