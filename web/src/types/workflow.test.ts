import { describe, expect, it } from "vitest";
import {
  builderStateToGraph,
  builderStateToActionYaml,
  builderStateToDefinition,
  definitionToBuilderState,
  updateWorkflowTask,
  validateWorkflow,
  type WorkflowBuilderState,
  type WorkflowTask,
  type WorkflowYamlDefinition,
} from "./workflow";

function task(overrides: Partial<WorkflowTask> = {}): WorkflowTask {
  return {
    id: "task-1",
    name: "process_cache",
    action: "core.echo",
    input: {},
    position: { x: 0, y: 0 },
    ...overrides,
  };
}

function state(workflowTask: WorkflowTask): WorkflowBuilderState {
  return {
    name: "cache_workflow",
    label: "Cache workflow",
    description: "",
    version: "1.0.0",
    packRef: "core",
    referenceVisibility: "public",
    referenceAllowedPackRefs: [],
    parameters: {},
    output: {},
    outputMap: {},
    vars: {},
    tasks: [workflowTask],
    tags: [],
    cancellationPolicy: "allow_finish",
  };
}

it("preserves the cancellation policy when saving and reopening a workflow", () => {
  const workflow = {
    ...state(task()),
    cancellationPolicy: "cancel_running" as const,
  };
  const definition = builderStateToDefinition(workflow);
  expect(definition.cancellation_policy).toBe("cancel_running");
  expect(builderStateToGraph(workflow).cancellation_policy).toBe(
    "cancel_running",
  );
  expect(
    definitionToBuilderState(definition, "core", workflow.name)
      .cancellationPolicy,
  ).toBe("cancel_running");
});

it("preserves a pinned external recovery policy when saving a workflow", () => {
  const recoveryPolicies = {
    process_cache: {
      account: "production",
      operation_input: "/operation_id",
      public_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
    },
  };
  const workflow = definitionToBuilderState(
    {
      ref: "core.cache_workflow",
      label: "Cache workflow",
      version: "1.0.0",
      tasks: [{ name: "process_cache", action: "core.echo" }],
      recovery_policies: recoveryPolicies,
    },
    "core",
    "cache_workflow",
  );

  expect(builderStateToDefinition(workflow).recovery_policies).toEqual(
    recoveryPolicies,
  );
  const renamed = updateWorkflowTask(workflow.tasks, workflow.tasks[0].id, {
    name: "process_records",
  });
  expect(
    builderStateToDefinition({ ...workflow, tasks: renamed }).recovery_policies,
  ).toEqual({ process_records: recoveryPolicies.process_cache });
  expect(
    builderStateToDefinition({ ...workflow, tasks: [] }).recovery_policies,
  ).toBeUndefined();
});

describe("iterate_cache workflow authoring", () => {
  it("round-trips the typed cache iteration block", () => {
    const workflowState = state(
      task({
        iterate_cache: {
          owner_type: "pack",
          owner_ref: "core",
          namespace: "inventory",
          generation: "{{ parameters.generation }}",
          page_size: 250,
          require_fresh: true,
        },
        batch_size: 25,
        concurrency: 4,
      }),
    );

    const graph = builderStateToGraph(workflowState);
    expect(graph.tasks[0].iterate_cache).toEqual(
      workflowState.tasks[0].iterate_cache,
    );
    expect(graph.tasks[0].batch_size).toBe(25);
    expect(graph.tasks[0].concurrency).toBe(4);

    const definition: WorkflowYamlDefinition = {
      ref: "core.cache_workflow",
      label: "Cache workflow",
      version: "1.0.0",
      tasks: graph.tasks,
    };
    const roundTrippedTask = definitionToBuilderState(
      definition,
      "core",
      "cache_workflow",
    ).tasks[0];
    expect(roundTrippedTask.iterate_cache).toEqual(
      workflowState.tasks[0].iterate_cache,
    );
    expect(roundTrippedTask.batch_size).toBe(25);
  });

  it("applies parser defaults when loading an omitted cache generation config", () => {
    const definition: WorkflowYamlDefinition = {
      ref: "core.cache_workflow",
      label: "Cache workflow",
      version: "1.0.0",
      tasks: [
        {
          name: "process_cache",
          action: "core.echo",
          iterate_cache: {
            owner_type: "system",
            namespace: "inventory",
          },
        },
      ],
    };

    expect(
      definitionToBuilderState(definition, "core", "cache_workflow").tasks[0]
        .iterate_cache,
    ).toEqual({
      owner_type: "system",
      owner_ref: undefined,
      namespace: "inventory",
      generation: "active",
      page_size: 100,
      require_fresh: false,
    });
  });

  it("validates selector fields, page bounds, and iteration exclusivity", () => {
    const errors = validateWorkflow(
      state(
        task({
          with_items: "{{ parameters.items }}",
          batch_size: 10,
          iterate_cache: {
            owner_type: "pack",
            namespace: "",
            generation: "latest",
            page_size: 1001,
            require_fresh: false,
          },
        }),
      ),
    );

    expect(errors).toContain(
      'Task "process_cache" cannot define both with_items and iterate_cache',
    );
    expect(errors).toContain(
      'Task "process_cache" cache owner reference is required for pack ownership',
    );
    expect(errors).toContain(
      'Task "process_cache" cache namespace is required',
    );
    expect(errors).toContain(
      'Task "process_cache" cache generation must be active, a positive generation ID, or an expression',
    );
    expect(errors).toContain(
      'Task "process_cache" cache page size must be between 1 and 1000',
    );
    expect(errors).not.toContain(
      'Task "process_cache" batch size requires with_items or iterate_cache',
    );
  });

  it("allows batch size and concurrency for cache iteration independently of page size", () => {
    const errors = validateWorkflow(
      state(
        task({
          iterate_cache: {
            owner_type: "system",
            namespace: "inventory",
            generation: "active",
            page_size: 100,
            require_fresh: false,
          },
          batch_size: 1,
          concurrency: 2,
        }),
      ),
    );

    expect(errors).not.toContain(
      'Task "process_cache" concurrency requires with_items or iterate_cache',
    );
    expect(errors).not.toContain(
      'Task "process_cache" batch size requires with_items or iterate_cache',
    );
  });
});

describe("workflow wait authoring", () => {
  it.each([
    { inquiry: "{{ task.request_approval.inquiry_id }}" },
    { execution: "{{ task.start_deploy.execution_id }}" },
    { work_queue_item: 91 },
  ])("round-trips $wait_for through the graph model", (waitFor) => {
    const workflowState = state(task({ wait_for: waitFor }));

    const graph = builderStateToGraph(workflowState);
    expect(graph.tasks[0].wait_for).toEqual(waitFor);

    const definition: WorkflowYamlDefinition = {
      ref: "core.cache_workflow",
      label: "Cache workflow",
      version: "1.0.0",
      tasks: graph.tasks,
    };
    expect(
      definitionToBuilderState(definition, "core", "cache_workflow").tasks[0]
        .wait_for,
    ).toEqual(waitFor);
  });

  it.each([0, -1, 1.5, Number.MAX_SAFE_INTEGER + 1])(
    "rejects invalid literal wait target %s",
    (target) => {
      expect(
        validateWorkflow(state(task({ wait_for: { execution: target } }))),
      ).toContain(
        'Task "process_cache" execution wait target must be a positive integer',
      );
    },
  );

  it("requires wait target strings to be pure template expressions", () => {
    expect(
      validateWorkflow(
        state(task({ wait_for: { work_queue_item: "item-{{ index }}" } })),
      ),
    ).toContain(
      'Task "process_cache" work_queue_item wait target must be a template expression like {{ parameters.items }}',
    );
  });

  it("rejects unsupported wait targets loaded from an external definition", () => {
    const malformedTask = task({
      wait_for: { inquiry: 42 },
      with_items: "{{ parameters.items }}",
    });
    Reflect.deleteProperty(malformedTask.wait_for ?? {}, "inquiry");
    Reflect.set(malformedTask.wait_for ?? {}, "unknown", 42);

    const errors = validateWorkflow(state(malformedTask));
    expect(errors).toContain(
      'Task "process_cache" has an unsupported wait target',
    );
    expect(errors).toContain(
      'Task "process_cache" cannot define wait_for together with iteration',
    );
  });

  it("rejects wait targets combined with iteration", () => {
    expect(
      validateWorkflow(
        state(
          task({
            wait_for: { inquiry: "{{ task.request.inquiry_id }}" },
            with_items: "{{ parameters.items }}",
          }),
        ),
      ),
    ).toContain(
      'Task "process_cache" cannot define wait_for together with iteration',
    );
  });

  it("rejects wait targets on tasks in cyclic graph regions", () => {
    const first = task({
      name: "first",
      wait_for: { inquiry: "{{ task.request.inquiry_id }}" },
      next: [{ do: ["second"] }],
    });
    const second = task({ name: "second", next: [{ do: ["first"] }] });

    expect(
      validateWorkflow({ ...state(first), tasks: [first, second] }),
    ).toContain('Task "first" cannot define wait_for in a cyclic graph region');
  });
});

it("keeps output policy in companion action YAML and outside the workflow graph", () => {
  const definition: WorkflowYamlDefinition = {
    ref: "example.flow",
    label: "Flow",
    version: "1.0.0",
    tasks: [],
    output_policy: JSON.parse(
      '{"stdout":"sanitized","stderr":"secret","error":"public"}',
    ),
    output: { token: { type: "string", secret: true } },
  };
  const workflowState = definitionToBuilderState(definition, "example", "flow");
  const action = builderStateToActionYaml(workflowState);
  expect(action.output_policy).toEqual(definition.output_policy);
  expect(action.output_format).toBe("json");
  expect(action.output).toEqual(definition.output);
  expect(builderStateToGraph(workflowState)).not.toHaveProperty(
    "output_policy",
  );
  expect(builderStateToGraph(workflowState)).not.toHaveProperty(
    "output_format",
  );
});
