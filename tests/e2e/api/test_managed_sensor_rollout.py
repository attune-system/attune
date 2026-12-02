"""Run a released sensor through reconciliation and recorded rule admission."""

import os
import time
import uuid
from textwrap import dedent

import pytest
import yaml
from helpers.polling import wait_for_condition, wait_for_execution_status


pytestmark = [
    pytest.mark.api,
    pytest.mark.integration,
    pytest.mark.skipif(os.getenv("ATTUNE_MANAGED_SENSOR_ROLLOUT") != "1",
                       reason="requires the owned recorded-consumer rollout with a sensor service"),
]


def _write(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(yaml.safe_dump(value))


@pytest.mark.parametrize("runtime", [
    "python",
    pytest.param("nodejs", marks=pytest.mark.skipif(
        os.getenv("ATTUNE_MANAGED_SENSOR_NODE22") != "1",
        reason="requires Node.js 22 available as node without a node22 executable",
    )),
])
def test_released_sensor_reconciles_and_runs_managed_rule(client, tmp_path, runtime):
    ref = "sensor_rollout_" + uuid.uuid4().hex[:10]
    pack = tmp_path / ref
    sensor_ref, trigger_ref, rule_ref = f"{ref}.probe", f"{ref}.tick", f"{ref}.forward"
    sensor_url = f"/api/v1/sensors/{sensor_ref}"
    fields = {"message": {"type": "string", "required": True}}

    sensor = {
        "ref": sensor_ref, "label": "Rollout sensor", "runner_type": runtime,
        "entry_point": "probe.py", "enabled": False, "trigger_types": [trigger_ref],
        "parameters": {"marker": {"type": "string", "default": "initial"}},
    }
    python_program = '''
        import json, os, sys, threading
        from urllib.request import Request, urlopen

        assert "ATTUNE__DATABASE__URL" not in os.environ
        boot = json.load(sys.stdin)
        for rule in boot["triggers"]:
            body = {"trigger_ref": rule["trigger_ref"], "trigger_instance_id": f"rule_{rule['id']}",
                    "config": rule["config"], "payload": {"message": boot["config"]["marker"]}}
            request = Request(os.environ["ATTUNE_API_URL"].rstrip("/") + "/api/v1/events",
                              data=json.dumps(body).encode(), headers={
                                  "Content-Type": "application/json",
                                  "Authorization": "Bearer " + os.environ["ATTUNE_API_TOKEN"],
                              }, method="POST")
            with urlopen(request, timeout=10) as response:
                assert response.status == 201
        threading.Event().wait()
    '''
    node_program = r'''
        const {readFileSync} = require("node:fs");
        const assert = require("node:assert/strict");
        async function main() {
            assert.match(process.version, /^v22\./);
            assert.equal(process.env.ATTUNE__DATABASE__URL, undefined);
            const boot = JSON.parse(readFileSync(0, "utf8"));
            for (const rule of boot.triggers) {
                const response = await fetch(new URL("/api/v1/events", process.env.ATTUNE_API_URL), {
                    method: "POST",
                    headers: {
                        "Content-Type": "application/json",
                        "Authorization": "Bearer " + process.env.ATTUNE_API_TOKEN,
                    },
                    body: JSON.stringify({
                        trigger_ref: rule.trigger_ref, trigger_instance_id: "rule_" + rule.id,
                        config: rule.config, payload: {message: boot.config.marker},
                    }),
                });
                assert.equal(response.status, 201);
            }
            setInterval(() => {}, 30000);
        }
        main().catch(error => {
            console.error(error.message);
            process.exitCode = 1;
        });
    '''
    if runtime == "nodejs":
        sensor.update(entry_point="probe.js", runtime_version_constraint=">=22,<23")
    _write(pack / "sensors/probe.yaml", sensor)
    (pack / "sensors" / sensor["entry_point"]).write_text(
        dedent(node_program if runtime == "nodejs" else python_program)
    )
    _write(pack / "triggers/tick.yaml", {
        "ref": trigger_ref, "label": "Rollout trigger", "enabled": True, "output": fields,
    })
    _write(pack / "actions/echo.yaml", {
        "ref": f"{ref}.echo", "label": "Echo sensor input", "runner_type": "python",
        "entry_point": "echo.py", "output_format": "json", "parameters": fields, "output": fields,
        "default_execution_permission_set_refs": [],
    })
    (pack / "actions/echo.py").write_text("import sys\nprint(sys.stdin.read())\n")
    _write(pack / "rules/forward.yaml", {
        "ref": rule_ref, "label": "Forward sensor input", "trigger_ref": trigger_ref,
        "action_ref": f"{ref}.echo", "enabled": True, "permission_set_refs": [],
        "action_params": {"message": "{{ event.payload.message }}"},
    })

    def publish(version, *, force=False):
        _write(pack / "pack.yaml", {"ref": ref, "name": "Owned sensor rollout", "version": version})
        client.upload_pack(str(pack), force=force)

    def toggle(enabled):
        state = "enable" if enabled else "disable"
        client.post(f"{sensor_url}/{state}").raise_for_status()

    def events():
        return client.list_events(trigger_ref=trigger_ref)

    def wait_for_count(count):
        wait_for_condition(lambda: len(events()) >= count, timeout=30, poll_interval=0.2,
                           error_message=f"Sensor did not emit bootstrap event {count}")

    def assert_stable(count):
        # Observe more than two two-second direct-manager reconciliation ticks.
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            assert len(events()) == count, "Unchanged sensor started another process generation"
            time.sleep(0.2)

    publish("1.0.0")
    try:
        toggle(True)
        wait_for_count(1)
        assert_stable(1)
        toggle(False)
        publish("1.0.1", force=True)
        toggle(True)
        wait_for_count(2)
        assert_stable(2)
        client.put(sensor_url, json={"config": {"marker": "updated"}}).raise_for_status()
        wait_for_count(3)
        assert_stable(3)
        publish("1.0.2", force=True)
        wait_for_count(4)
        assert_stable(4)
        rows = []

        def executions_ready():
            rows[:] = client.list_executions(action_ref=f"{ref}.echo", limit=10)
            return len(rows) == 4

        wait_for_condition(executions_ready, timeout=30, poll_interval=0.2,
                           error_message="Released sensor events did not reach the managed action")
        outputs = []
        for row in rows:
            execution = wait_for_execution_status(client, row["id"], "completed", timeout=30)
            response = client.get(f"/api/v1/enforcements/{execution['enforcement']}")
            response.raise_for_status()
            enforcement = response.json()["data"]
            assert enforcement["rule_ref"] == rule_ref
            assert enforcement["event"] in {event["id"] for event in events()}
            outputs.append(execution["result"]["message"])
        assert sorted(outputs) == ["initial", "initial", "updated", "updated"]
    finally:
        toggle(False)
