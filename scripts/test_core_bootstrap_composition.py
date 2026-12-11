#!/usr/bin/env python3
"""Offline inventory of the actual shipped core archive, not executable stand-ins."""
import importlib.util
import io
from pathlib import Path
import tarfile
import tempfile
import unittest

import yaml

ROOT = Path(__file__).resolve().parent.parent
CORE = ROOT / "packs/core"
SPEC = importlib.util.spec_from_file_location("core_publisher", ROOT / "scripts/bootstrap_core_pack.py")
publisher = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(publisher)


class CoreCompositionTests(unittest.TestCase):
    def test_owned_archive_preserves_every_actual_file_and_metadata_body(self):
        archive = publisher.deterministic_archive(CORE)
        self.assertEqual(archive, publisher.deterministic_archive(CORE))
        with tempfile.TemporaryDirectory(prefix="core-composition-") as directory:
            # Locally generated archive, with Python's traversal/link-safe data filter.
            # nosemgrep: trailofbits.python.tarfile-extractall-traversal.tarfile-extractall-traversal
            with tarfile.open(fileobj=io.BytesIO(archive), mode="r:gz") as source:
                source.extractall(directory, filter="data")
            owned = Path(directory) / "core"
            expected = {str(path.relative_to(CORE)): path.read_bytes() for path in CORE.rglob("*") if path.is_file()}
            actual = {str(path.relative_to(owned)): path.read_bytes() for path in owned.rglob("*") if path.is_file()}
            self.assertEqual(actual, expected)
            for relative in expected:
                self.assertEqual((CORE / relative).stat().st_mode & 0o111, (owned / relative).stat().st_mode & 0o111, relative)
            for folder, count in (("actions", 4), ("triggers", 7), ("sensors", 1), ("runtimes", 14), ("permission_sets", 5)):
                self.assertEqual(len(list((owned / folder).glob("*.yaml"))), count, folder)

    def test_core_actions_need_only_native_and_have_no_script_fallback(self):
        manifest = yaml.safe_load((CORE / "pack.yaml").read_text())
        self.assertEqual(manifest["runtime_deps"], ["native"])
        self.assertFalse(manifest["testing"]["enabled"])
        self.assertFalse(manifest["testing"].get("runners"))
        self.assertFalse(list((CORE / "actions").glob("*.py")))
        self.assertFalse(list((CORE / "actions").glob("*.sh")))
        for name in ("echo", "sleep", "noop", "http_request"):
            action = yaml.safe_load((CORE / "actions" / (name + ".yaml")).read_text())
            self.assertEqual(action["runner_type"], "native")
            self.assertEqual(action["entry_point"], "bin/" + name)
            self.assertNotIn("required_worker_runtimes", action)
            self.assertEqual(action["parameter_delivery"], "stdin")
            self.assertEqual(action["parameter_format"], "json")
            self.assertNotIn("permission_set_refs", action)

    def test_reserved_platform_policy_definitions_match_catalog_without_local_rescoping(self):
        catalog = ROOT / "crates/common/src/platform_catalog/permission_sets"
        self.assertEqual({path.stem for path in catalog.glob("*.yaml")}, {"admin", "editor", "executor", "viewer"})
        for source in catalog.glob("*.yaml"):
            actual = yaml.safe_load((CORE / "permission_sets" / source.name).read_text())
            canonical = yaml.safe_load(source.read_text())
            self.assertEqual(actual, canonical, source.name)
            self.assertNotIn("scope", actual)
            self.assertTrue(all("scope" not in grant and "managing_pack_id" not in grant.get("constraints", {}) for grant in actual["grants"]))
        # PR54's identity administration grant must survive core action removal.
        admin = yaml.safe_load((CORE / "permission_sets/admin.yaml").read_text())
        identity_grants = [grant for grant in admin["grants"] if grant["resource"] == "identities"]
        self.assertEqual(len(identity_grants), 1)
        self.assertIn("manage", identity_grants[0]["actions"])
        # key_creator is an actual pack-owned runtime policy, NOT a reserved
        # platform role. Its local envelope must survive independently.
        self.assertFalse((catalog / "key_creator.yaml").exists())
        self.assertEqual(yaml.safe_load((CORE / "permission_sets/key_creator.yaml").read_text())["ref"], "core.key_creator")

    def test_shipped_refs_and_canonical_installer_are_explicit(self):
        self.assertEqual(publisher.bundled_pack_version(CORE), "1.0.13")
        actions = {yaml.safe_load(path.read_text())["ref"] for path in (CORE / "actions").glob("*.yaml")}
        self.assertEqual(actions, {"core.echo", "core.noop", "core.sleep", "core.http_request"})
        sensor = yaml.safe_load((CORE / "sensors/timer_sensor.yaml").read_text())
        triggers = {yaml.safe_load(path.read_text())["ref"] for path in (CORE / "triggers").glob("*.yaml")}
        self.assertTrue(set(sensor["trigger_types"]).issubset(triggers))
        self.assertTrue((CORE / "sensors" / sensor["entry_point"]).is_file())
        self.assertFalse(list((CORE / "workflows").glob("*.yaml")))
        self.assertFalse((CORE / "actions/workflows").exists())
        self.assertFalse(list((CORE / "queues").glob("*.yaml")))

    def test_sleep_and_noop_only_declare_their_control_parameters(self):
        for name, parameter in (("sleep", "seconds"), ("noop", "exit_code")):
            with self.subTest(action=name):
                metadata = yaml.safe_load((CORE / "actions" / f"{name}.yaml").read_text())
                self.assertEqual(set(metadata["parameters"]), {parameter})

    def test_real_action_entrypoints_and_runtime_grant_refs_resolve_in_shipped_tree(self):
        policies = {yaml.safe_load(path.read_text())["ref"] for path in (CORE / "permission_sets").glob("*.yaml")}
        for path in (CORE / "actions").glob("*.yaml"):
            action = yaml.safe_load(path.read_text())
            with self.subTest(action=action["ref"]):
                self.assertEqual(action["entry_point"], "bin/" + path.stem)
                self.assertTrue(set(action.get("default_execution_permission_set_refs", [])).issubset(policies))
    def test_distributable_selects_actual_core_version_and_existing_api_credential(self):
        version = publisher.bundled_pack_version(CORE)
        manifest = ROOT / "docker/distributable/docker-compose.yaml"
        services = yaml.safe_load(manifest.read_text())["services"]
        bootstrap = services["init-packs"]
        self.assertTrue(bootstrap["image"].endswith("/attune/init-packs:${ATTUNE_INIT_PACKS_IMAGE_TAG:-core-" + version + "}"))
        self.assertNotIn("ATTUNE_IMAGE_TAG", bootstrap["image"])
        environment = bootstrap["environment"]
        self.assertEqual(environment["ATTUNE_CORE_PACK_VERSION"], "${ATTUNE_CORE_PACK_VERSION:-" + version + "}")
        self.assertEqual(environment["ATTUNE_CORE_PACK_DIGEST"], "${ATTUNE_CORE_PACK_DIGEST:-}")
        self.assertEqual(environment["ATTUNE_BOOTSTRAP_TOKEN"], "${ATTUNE_BOOTSTRAP_TOKEN:-}")
        self.assertEqual(environment["ATTUNE_BOOTSTRAP_MODE"], "api")
        self.assertFalse(any(key.startswith("DB_") for key in environment))
        self.assertFalse(bootstrap.get("volumes"))
        self.assertNotIn("core-1.0.3", manifest.read_text())

    def test_only_source_compose_supplies_a_development_jwt_default(self):
        def environments(path):
            return {name: service.get("environment", {}) for name, service in
                    yaml.safe_load(path.read_text())["services"].items()}

        bundle = ROOT / "docker/distributable"
        key = "ATTUNE__SECURITY__JWT_SECRET"
        consumers = {name: env[key] for name, env in
                     environments(bundle / "docker-compose.yaml").items() if key in env}
        self.assertEqual(set(consumers), {
            "api", "executor", "notifier", "supervisor", "worker-shell", "worker-python",
            "worker-node", "worker-full", "sensor", "pack-release-upgrade",
        })
        for name, expression in consumers.items():
            self.assertRegex(expression, r"^\$\{JWT_SECRET:\?[^}]+\}$", name)
        security = yaml.safe_load((bundle / "config.docker.yaml").read_text())["security"]
        self.assertNotIn("jwt_secret", security)
        self.assertIn("${JWT_SECRET:-", environments(ROOT / "docker-compose.yaml")["api"][key])

    def test_distributable_backend_credentials_have_no_fallback(self):
        bundle = ROOT / "docker/distributable"
        services = yaml.safe_load((bundle / "docker-compose.yaml").read_text())["services"]
        base_config = yaml.safe_load((bundle / "config.docker.yaml").read_text())
        self.assertEqual(base_config["database"]["url"], "")
        self.assertEqual(base_config["message_queue"]["url"], "")
        postgres, rabbit = services["postgres"], services["rabbitmq"]
        self.assertNotIn("ports", postgres)
        self.assertNotIn("ports", rabbit)
        pg_password = postgres["environment"]["POSTGRES_PASSWORD"]
        mq_password = rabbit["environment"]["RABBITMQ_DEFAULT_PASS"]
        self.assertRegex(pg_password, r"^\$\{ATTUNE_POSTGRES_PASSWORD:\?[^}]+\}$")
        self.assertRegex(mq_password, r"^\$\{ATTUNE_RABBITMQ_PASSWORD:\?[^}]+\}$")
        for job in ("migrations", "init-user"):
            self.assertEqual(services[job]["environment"]["DB_PASSWORD"], pg_password)
        self.assertFalse(any("init-roles.sql" in mount for mount in services["migrations"]["volumes"]))
        consumers = (
            "api", "executor", "supervisor", "notifier", "sensor",
            "worker-shell", "worker-python", "worker-node", "worker-full",
        )
        database_url = f"postgresql://attune:{pg_password}@postgres:5432/attune"
        mq_url = f"amqp://attune:{mq_password}@rabbitmq:5672"
        for name in consumers:
            with self.subTest(service=name):
                self.assertEqual(services[name]["environment"]["ATTUNE__DATABASE__URL"], database_url)
                self.assertEqual(services[name]["environment"]["ATTUNE__MESSAGE_QUEUE__URL"], mq_url)
        self.assertEqual(services["pack-release-upgrade"]["environment"]["ATTUNE__DATABASE__URL"], database_url)
        self.assertEqual(services["sensor"]["environment"]["ATTUNE_MQ_URL"], mq_url)
        self.assertEqual(services["supervisor"]["depends_on"]["rabbitmq"]["condition"], "service_healthy")

    def test_source_supervisor_supplies_broker_url_with_distributable_config(self):
        services = yaml.safe_load((ROOT / "docker-compose.yaml").read_text())["services"]
        supervisor = services["supervisor"]
        key = "ATTUNE__MESSAGE_QUEUE__URL"
        self.assertEqual(supervisor["environment"][key], services["api"]["environment"][key])
        self.assertEqual(supervisor["depends_on"]["rabbitmq"]["condition"], "service_healthy")

    def test_published_agent_and_db_jobs_default_to_nonroot(self):
        docker = ROOT / "docker"
        for image, user in {
            "agent": "1000:1000",
            "init-user": "postgres",
            "migrations": "postgres",
        }.items():
            with self.subTest(image=image):
                lines = (docker / f"Dockerfile.{image}-package").read_text().splitlines()
                users = [line for line in lines if line.startswith("USER ")]
                self.assertEqual(users[-1:], [f"USER {user}"])

        services = yaml.safe_load((docker / "distributable/docker-compose.yaml").read_text())["services"]
        self.assertEqual(services["migrations"]["user"], "postgres")
        self.assertEqual(services["init-user"]["user"], "postgres")
        initializer = services["init-agent"]
        self.assertEqual(initializer["user"], "0:0")
        self.assertEqual(initializer["volumes"], ["agent_bin:/opt/attune/agent"])
        self.assertNotIn("environment", initializer)
        self.assertEqual(initializer["entrypoint"][:2], ["/bin/sh", "-c"])
        self.assertIn("cp /usr/local/bin/attune-agent /opt/attune/agent/attune-agent", initializer["entrypoint"][2])
        for name in ("worker-shell", "worker-python", "worker-node", "worker-full", "sensor"):
            self.assertEqual(services[name]["user"], "1000:1000", name)
            self.assertIn("agent_bin:/opt/attune/agent:ro", services[name]["volumes"], name)

    def test_build_metadata_derives_version_and_includes_real_native_binary_inputs(self):
        workflow = (ROOT / ".github/workflows/publish.yml").read_text()
        self.assertIn('core_pack_version=$(awk -F', workflow)
        self.assertIn('packs/core/pack.yaml)', workflow)
        self.assertIn('tags+=("core-${{ needs.metadata.outputs.core_pack_version }}")', workflow)
        dockerfile = (ROOT / "docker/Dockerfile.init-packs-package").read_text()
        self.assertIn("COPY packs/ /source/packs/", dockerfile)
        self.assertIn("COPY dist/core-timer-sensor/ /source/packs/core/sensors/bin/", dockerfile)
        self.assertIn("COPY dist/core-actions/ /source/packs/core/actions/bin/", dockerfile)
        self.assertIn("crates/core-actions/Cargo.toml", workflow)
        self.assertIn("verify_static \"$action_binary\"", workflow)
        for architecture in ("linux-amd64", "linux-arm64"):
            self.assertIn("/source/packs/core/sensors/bin/" + architecture + "/attune-core-timer-sensor", dockerfile)
        for text in (workflow, dockerfile, (ROOT / "scripts/bootstrap_core_pack.py").read_text()):
            self.assertNotIn("core-1.0.3", text)
        # The publisher derives its version from actual content, never a stale
        # release constant. A release digest still requires the packaged archive.
        self.assertIn('bundled_pack_version(pack_dir)', (ROOT / "scripts/bootstrap_core_pack.py").read_text())


if __name__ == "__main__":
    unittest.main()
