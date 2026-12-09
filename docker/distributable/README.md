# Attune Docker Dist Bundle

This directory is a distributable Docker bundle built from the main workspace compose setup.

It is designed to run Attune without building the Rust services locally:

- `api`, `executor`, `supervisor`, `notifier`, `agent`, and `web` pull published images
- database and user bootstrap run from local scripts shipped in this bundle
- `init-packs` loads the built-in packs and native timer sensor from its published image
- workers and sensor still use stock runtime images plus the published injected agent binaries

## Registry Defaults

The compose file defaults to:

- registry: `ghcr.io/attune-system`
- platform tag: `latest`
- independently selected core bootstrap image tag: `core-1.0.12`

Override them with env vars:

```bash
export ATTUNE_IMAGE_REGISTRY=ghcr.io/attune-system
export ATTUNE_IMAGE_TAG=latest
export ATTUNE_INIT_PACKS_IMAGE_TAG=core-1.0.12
export ATTUNE_CORE_PACK_VERSION=1.0.12
```

Select compatible coordinated platform and bootstrap images before deployment.
The core tag is a required source-release target, not a claim that it has been
built/published or that historical platform tags implement admission. Bootstrap
requires an existing deployment integration credential in
`ATTUNE_BOOTSTRAP_TOKEN`, supplied through operator provisioning. It receives
no database credentials, creates no identities, and mounts no active pack,
runtime or artifact volumes.

`ATTUNE_CORE_PACK_DIGEST` is optional and defaults empty. Populate it only from
the actual canonical immutable `pack.tar.gz` after native timer binaries for
both architectures have been packaged. A container image digest, source-only
tarball hash or Python upload-tarball hash is not this release digest. The
release workflow derives the core version/image tag from `packs/core/pack.yaml`;
no fixed external registry checksum is rewritten by this bundle. No archive
digest or successful publication is claimed by the version defaults.

If the registry requires auth:

```bash
docker login ghcr.io
```

## Run

Supply `JWT_SECRET` from the installation's secret manager before using the
bundle. Generate at least 32 random bytes for a new installation. Also set
`ATTUNE_POSTGRES_PASSWORD` and `ATTUNE_RABBITMQ_PASSWORD` to two independently
generated passwords. Run `openssl rand -hex 32` separately for each password
and store the results in the secret manager. The hex format works in both raw
password fields and connection URLs without escaping. Compose requires all
three settings. Keep them stable across restarts and upgrades. If supplying
them via `docker compose --env-file`, keep the file outside the bundle with
permissions restricted to the operator. Use `docker compose config --quiet` to
validate without printing the resolved credentials.

PostgreSQL, AMQP, and RabbitMQ management are reachable on the Compose network.
The bundle publishes only the API, notifier, and web ports. For local backend
administration use `docker compose exec`.

From this directory:

```bash
docker compose up -d
```

Or with an explicit tag:

```bash
ATTUNE_IMAGE_TAG=sha-xxxxxxxxxxxx docker compose up -d
```

For updates and compatible rollbacks that replace the API container, recreate the sensor
after the new API is healthy so its loopback endpoint uses the new container's
network namespace. Changing the image tag can refresh the shared agent binaries.
Drain running executions and stop the workers and sensor with the current API
still available before refreshing those binaries. Apply the same image tag to
the API, sensor and remaining services in this order:

```bash
docker compose stop worker-shell worker-python worker-node worker-full sensor && \
ATTUNE_IMAGE_TAG=sha-xxxxxxxxxxxx docker compose up -d --wait api && \
  ATTUNE_IMAGE_TAG=sha-xxxxxxxxxxxx docker compose up -d --force-recreate sensor && \
  ATTUNE_IMAGE_TAG=sha-xxxxxxxxxxxx docker compose up -d
```

For a rollback to a release without staged delivery, let the current sensor
drain with the current API still running. Preserve any unfinished staging,
including its volume, relative paths, and sensor ownership. Use the older
bundle and image tag to downgrade the sensor manager before replacing the API.
Once the older API is healthy, recreate the downgraded sensor so that its
loopback endpoint uses the replacement API's network namespace.

### Transitioning existing database and broker volumes

The PostgreSQL and RabbitMQ bootstrap variables initialize empty data
directories. Existing volumes retain their stored passwords. Plan a maintenance
window and use the same Compose project, volume names, and compatible image
versions for this cutover.

1. Stage the two new passwords. Before replacing the broker container, record
   the node name and data directory from
   `docker compose exec rabbitmq su-exec rabbitmq rabbitmq-diagnostics status`.
   Set `ATTUNE_RABBITMQ_HOSTNAME` to the hostname part of the existing
   `rabbit@hostname` node name. Confirm it matches the data you intend to
   retain. A different node name can start a broker with an empty data
   directory on the same volume. If the old container is unavailable or the
   node name or data location was customized, identify and preserve the
   original node settings before starting RabbitMQ.
2. Quiesce ingress, drain running work, and stop the old stack with
   `docker compose stop`. Take recoverable backups of PostgreSQL and the stopped
   RabbitMQ volume. Install the updated bundle and load the staged settings.
   Start only the backends with `docker compose up -d --wait postgres rabbitmq`.
   Confirm there are no published backend ports and that RabbitMQ reports the
   recorded node name and existing queue state.
3. Use `docker compose exec -u postgres postgres psql -X -U attune -d attune`
   to open a PostgreSQL session through the container's local socket. Run
   `\password attune` and enter the new PostgreSQL password at the hidden
   prompts. The old bundle also created the unused login roles `svc_attune`
   and `attune_api`. Inspect them with `\du`. For each existing role with no
   operator-configured clients, run
   `ALTER ROLE role_name NOLOGIN PASSWORD NULL;` with its actual name. For a
   role used by external clients, coordinate a separate private password
   rotation and client update before resuming access.
4. Run `docker compose exec rabbitmq su-exec rabbitmq rabbitmqctl change_password attune`
   and enter the new RabbitMQ password at the prompt. This preserves the
   existing user, vhost permissions, and queues.
5. Run `docker compose up -d` using the same staged settings. Verify that the
   migration job completes, API is ready, workers and sensor reconnect, and
   broker-backed work completes. Before reopening ingress, verify that the
   legacy backend passwords are rejected. For PostgreSQL, run
   `docker compose exec postgres psql -X -h postgres -U attune -d attune -W -c 'SELECT 1'`
   with the new password and again with the legacy password. Expect success only
   with the new password. The TCP connection uses password authentication on
   stock volumes, while the local socket can use trust. If startup fails, keep
   ingress closed and reconcile the persisted and configured credentials.
   Keep the private passwords and original broker node identity in any
   rollback bundle and keep backend ports unpublished. Never remove the
   volumes to roll back this credential change.

See [PostgreSQL image initialization](https://hub.docker.com/_/postgres),
[RabbitMQ password changes](https://www.rabbitmq.com/docs/man/rabbitmqctl.8#change_password),
and [RabbitMQ backup and restore](https://www.rabbitmq.com/docs/backup).

### Upgrading from a bundle with a development signing key

Check the installation's provisioning history and secret references to determine
whether the deployment inherited the former fallback. Record the result without
retrieving or printing the current signing key. If the deployment used the
fallback or its signing-key provenance is unknown, plan a coordinated rotation:

1. Stage a new random signing key in the deployment secret manager. Keep it
   separate from the encryption key. Plan a rollback that also uses a private
   signing key.
2. Quiesce ingress and dispatch, and drain running work that uses delegated
   credentials. Recreate all configured JWT signers and verifiers with the same
   replacement, including API, notifier, executor and any direct-mode workers
   and sensors. Recreate the rest of the Compose services that received
   `JWT_SECRET` through this bundle when applying the updated configuration.
3. Old access, refresh and delegated JWTs cease to validate. Have users sign in
   again, integration clients exchange their integration credential for fresh
   JWTs, and managers reconnect and obtain fresh credentials. Verify login,
   authenticated notifier reconnect, worker registration and a fresh controlled
   execution before reopening ingress and dispatch. Review audit history for
   unauthorized activity if the fallback was used.

The source checkout's development Compose remains a separate local profile.

### Image identities

The published standalone agent runs as UID/GID 1000. Mount its configuration
and injected inputs readably and provision its runtime, home, and artifact
paths writable by that identity as required by the selected transport. The
distributed `init-agent` job is a separate copy-only root invocation to
preserve existing named volumes. Moving this job to UID/GID 1000 requires an
operator-owned migration that makes the `agent_bin` mount root and existing
binaries and version files writable by UID/GID 1000. Provision that ownership
for fresh volumes too. Verify an initial copy and an in-place refresh before
removing the override. The injected worker and sensor processes use UID/GID
1000 and read the agent volume read-only.

The web image runs as UID/GID 101 and keeps container port 80, host port 3000,
and `/health`. Docker's standard container networking permits the non-root
bind. Other runtimes must permit UID 101 to bind port 80 in the container
network namespace. The Helm workload supplies `NET_BIND_SERVICE` for this
purpose. Mount a writable `/tmp` for the nginx PID if using a read-only root
filesystem. Preserve UID 101 write access to the nginx cache and runtime
configuration directory if overriding their image paths with mounts.

The updated init-packs image uses UID/GID 1000 and preinstalled dependencies
in API mode. Select a bootstrap image built with this change. The source
Compose volume mode still provisions shared storage and
uses root for its ownership step. The published database jobs use the
PostgreSQL image's `postgres` OS user, as do the distro's stock-image jobs.
Keep mounted migration and bootstrap scripts readable and executable as
needed by that user. The migration and init-user database login privileges
are configured separately from the container user.

## Rebuild Bundle

Refresh this bundle and create a tarball from the workspace root:

```bash
bash scripts/package-docker-dist.sh
```

## Included Assets

- `docker-compose.yaml` - published-image compose stack
- `config.docker.yaml` - container config mounted into services
- `docker/` - init scripts
- `migrations/` - schema migrations for the bootstrap job

## Current Limitation

The publish workflow does not currently publish dedicated worker or sensor runtime images. This bundle therefore keeps using stock runtime images with the published `attune/agent` image for injection.
