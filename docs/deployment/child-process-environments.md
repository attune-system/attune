# Child-process environments

Action runtimes and managed sensors start subprocesses with a cleared environment.
Each service captures a selected baseline at startup. Final action and sensor
processes, dependency installers, and registered-runtime verification commands
receive that baseline rather than the service's complete environment.

## Default baseline

The baseline retains available values for `PATH`, `HOME`, `LANG`, `TZ`, and
`TMPDIR`. It also retains these locale variables:

```text
LC_ALL LC_CTYPE LC_NUMERIC LC_TIME LC_COLLATE LC_MONETARY LC_MESSAGES
LC_PAPER LC_NAME LC_ADDRESS LC_TELEPHONE LC_MEASUREMENT LC_IDENTIFICATION
```

The selection uses exact names. Other `LC_` variables do not pass through.
On Windows, the baseline also retains `SystemRoot`, `SystemDrive`, `WINDIR`,
`PATHEXT`, `USERPROFILE`, `TEMP`, and `TMP`.

Proxy settings, custom CA paths, package-manager settings, and cloud credentials
do not pass through by default. Runtime dependency setup uses its own HOME,
XDG configuration/cache directories, and pip configuration/cache settings under
the owned runtime environment directory.

## Operator passthrough

Worker and sensor configuration have independent allowlists:

```yaml
worker:
  passthrough_env: [HTTPS_PROXY, NO_PROXY, SSL_CERT_FILE]
sensor:
  passthrough_env: [HTTPS_PROXY, NO_PROXY, REQUESTS_CA_BUNDLE]
```

Both lists default to empty. Names must be exact environment-variable names,
without wildcards. Duplicate names and the reserved `ATTUNE_` namespace produce
a configuration error. A selected variable that is absent from the service
environment remains absent from child processes.

Environment overrides accept comma-separated names:

```bash
ATTUNE__WORKER__PASSTHROUGH_ENV=HTTPS_PROXY,NO_PROXY,SSL_CERT_FILE
ATTUNE__SENSOR__PASSTHROUGH_ENV=HTTPS_PROXY,NO_PROXY,REQUESTS_CA_BUNDLE
```

To clear an override, remove the environment variable and use an empty YAML list.
Restart the service after changing its allowlist or selected variable values.
The service keeps an immutable snapshot for its lifetime.

Named passthrough deliberately exposes a value to pack-controlled code, including
dependency build hooks. Lowercase proxy names require separate entries when a
tool uses them. A CA variable must point to a file available inside the child
container or host.

## Runtime and execution values

For actions, explicit worker context overrides the baseline. Runtime `env_vars`
then apply their set, prepend, or append operation. Parameter-delivery metadata
and admitted execution-request `env_vars` follow. Runtime and execution-request values
cannot replace the reserved Attune context.

Caller overrides default to denied. Trusted runtime metadata may declare exact
ordinary application names in the canonical v1 execution configuration:

```yaml
execution_config:
  permitted_caller_env: [APP_REGION, LOG_LEVEL]
  env_vars:
    LOG_LEVEL: info
```

Declarations must be arrays of unique portable names (`[A-Za-z_][A-Za-z0-9_]*`),
without wildcards, nulls or case-insensitive duplicates. Interpreter, linker,
shell startup, search path, home/configuration discovery, locale, temporary-directory
and Attune controls are forbidden even when listed. Examples include `BASH_ENV`,
`PYTHONPATH`, `LUA_INIT`, `LUA_PATH`, `LUA_CPATH`, `NODE_OPTIONS`, `LD_PRELOAD`,
`PATH`, `HOME`, and `ATTUNE_API_TOKEN`. The `LUA_` family includes versioned
startup/module-path controls such as `LUA_INIT_5_4`; Lua can execute startup
code before the fixed script ([Lua standalone contract](https://www.lua.org/manual/5.4/manual.html#7)).
Operator `env_vars` and passthrough settings remain separate trusted configuration.
Declare only names whose values the fixed action treats as data.

Admission reads the immutable executable snapshot, requiring the captured parent
runtime and every eligible available captured version to permit each name.
Version eligibility uses the action's captured constraint. Differing declarations
may therefore reject a request before worker placement; policy errors name the
variable, never its value. The worker also checks the exact captured version it
selects after placement. Authoring edits do not change existing selections.
Workflow/callback inheritance and retries are validated at repository creation
against their own target snapshot; a wider parent declaration grants no child
permission. Queue and enforcement producers supply no overrides by default.
Invalid stored overrides fail execution rather than being silently stripped.
No new snapshot format or compatibility reader is introduced.

Prepend and append operations read selected or explicitly supplied values.
They do not retrieve excluded values from the ambient service environment.
Selected non-UTF-8 OS values remain intact unless an explicit string-valued
runtime or execution setting replaces them.

Execution API tokens come only from the execution's permission snapshot.
No-permission actions receive no `ATTUNE_API_TOKEN`. Dependency setup does not
receive an action or sensor API token. Parameters and key-backed inputs retain
their existing stdin delivery contract.

Managed sensors receive their scoped sensor API token and workload context.
Sensors emit events through `POST /api/v1/events`. The manager supplies neither
`ATTUNE_MQ_URL` nor `ATTUNE_MQ_EXCHANGE` to sensor processes. The sensor service
still uses its own broker connection for lifecycle handling and internal alerts.

## Helm worker pools

The canonical chart lives in the sibling `attune-charts` repository. Each
`actionWorkers` or `sensorWorkers` pool accepts `passthroughEnv`:

```yaml
actionWorkers:
  - name: python
    image: python:3.12-slim
    runtimes: [python, shell]
    passthroughEnv: [HTTPS_PROXY]
    env:
      - name: HTTPS_PROXY
        value: http://proxy.example.internal:3128
```

`env` supplies values to the service container. `passthroughEnv` selects which
of those values reach pack processes.

Action-worker containers import the database URL, broker URL, JWT signing secret,
and encryption key through individual Secret references. Sensor-worker containers
import the first three. Schema and broker readiness containers import their own
required keys. Worker pools do not import the entire runtime Secret.

## Legacy runtime discovery and sensor launch

Automatic legacy runtime discovery can execute the exact verification commands
from the bundled platform catalog. To enable a custom probe or a custom
version's interpreter fallback, set `ATTUNE_LEGACY_RUNTIME_DIGESTS` on
each relevant manager to a comma-separated list of reviewed lowercase SHA-256
digests. The manager logs the required digest at debug level when it declines a
probe. Review the executable and all arguments before admitting the digest.

The digest covers the RFC 8785 canonical JSON object with four fields.
`runtime_ref` identifies the runtime. `version` is the version string or
`null` for a default runtime. `commands` is the full verification command
array or `null`. `interpreter` is the configured binary for a version's
implicit `--version` check or `null` when commands are specified.

Legacy sensors may launch release-local native entrypoints and use the exact
execution configuration from the platform catalog. For catalog Node.js versions,
the manager may use the catalog's `node` fallback when it verifies the selected
version, while retaining the catalog's launch arguments and setup. Custom legacy
sensor interpreters and setup commands require separate admission in the same setting.
That digest covers the RFC 8785 canonical JSON object with `runtime_ref`,
`version`, and `sensor_execution_config`. The last field is the parsed
execution configuration serialized with its default fields. A rejected launch
logs the digest at debug level so operators can review the definition and
admit it. Manager environment clearing keeps this setting out of workloads.

## Isolation boundary

This policy controls environment inheritance. Linux production entrypoints for
`attune-worker`, `attune-agent`, `attune-sensor`, `attune-sensor-agent`, and
`attune-api` additionally disable and verify parent dumpability with
`PR_SET_DUMPABLE(0)` before runtime initialization, configuration/credential
loading, runtime detection, setup, or verification. Failure to apply or verify
this protection stops Linux startup. The API is included because pack handling
can launch setup/test/runtime verification commands. Shared library constructors
and in-process tests do not change process dumpability.

Protection takes effect only after the entrypoint call succeeds. It does not
prevent inspection before that point or revoke inspection access already acquired
by an existing same-UID attacker.

This blocks unprivileged same-UID ptrace and ptrace-gated procfs reads of the
protected parent (including initial environment and memory), and disables its
core dumps. It does not hide all procfs metadata. Privileged tracers with the
relevant `CAP_SYS_PTRACE` authority can bypass the restriction; run pack hosts
without that capability. Services must not change OS credentials or re-enable
dumpability after startup. Ordinary child exec remains supported and can reset
the child's dumpability: sibling child token/memory inspection remains a risk.
Non-Linux builds continue without this Linux-specific protection; no equivalent
parent-inspection guarantee is made there.

This mitigation is not full execution isolation. Same-UID signals, writable
mounts, shared runtime poisoning, sibling processes, worker-held control-plane
credentials, and network access remain unresolved isolation boundaries (roadmap
issue137 and findings s-2/s-23 remain open). It does not isolate files,
networks, or shared mounts. Pack code still runs with
the operating-system privileges of its configured runtime container or host.

The shared implementation is `crates/common/src/child_process_environment.rs`.
Worker process/native builders and sensor command builders apply it before
adding explicit context. Regression tests use owned subprocesses with dummy
service credentials, without mutating the test runner's environment.


The startup guard is `crates/common/src/parent_process_protection.rs`.
`cargo test -p attune-common --test parent_process_protection_tests -- --nocapture`
uses only owned same-UID processes with a dummy initial environment. It observes
real dumpability, reports host-restricted baseline access honestly, asserts
protected procfs denial, and exercises cleared child environments and stdin JSON.
The driver never changes its own dumpability; all children are joined.

For the Bubblewrap namespace and filesystem boundary and its remaining
setup and manager-credential gaps, see [Workload isolation](workload-isolation.md).
