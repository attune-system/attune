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
- independently selected core bootstrap image tag: `core-1.0.10`

Override them with env vars:

```bash
export ATTUNE_IMAGE_REGISTRY=ghcr.io/attune-system
export ATTUNE_IMAGE_TAG=latest
export ATTUNE_INIT_PACKS_IMAGE_TAG=core-1.0.10
export ATTUNE_CORE_PACK_VERSION=1.0.10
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
bundle. Generate at least 32 random bytes for a new installation. Compose
requires a nonempty value and passes the same signing key to the services
that use it. From this directory:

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
- `docker/` - init scripts and SQL helpers
- `migrations/` - schema migrations for the bootstrap job

## Current Limitation

The publish workflow does not currently publish dedicated worker or sensor runtime images. This bundle therefore keeps using stock runtime images with the published `attune/agent` image for injection.
