import { useEffect, useId, useRef, useState } from "react";
import {
  keepPreviousData,
  useMutation,
  useQuery,
  useQueryClient,
} from "@tanstack/react-query";
import { Link, useNavigate } from "react-router-dom";
import { ExecutionsService } from "@/api";
import { workflowRecoveryLineageKey } from "@/hooks/useExecutions";

type WorkflowRecoveryPreview = Awaited<
  ReturnType<typeof ExecutionsService.previewWorkflowRecovery>
>["data"];

const unavailableReasons: Record<string, string> = {
  not_failed: "Recovery requires a failed or cancelled workflow.",
  cancelled: "This failed run has cancellation history that prevents recovery.",
  cancellation_pending:
    "Wait for cancellation and any running tasks to finish.",
  cancellation_boundary_unproven:
    "Attune could not verify a safe place to continue. A task may have already started.",
  queue_lease_unavailable:
    "The original queue item lease expired or was released.",
  attempt_still_unsettled:
    "Attune could not verify that an earlier task attempt stopped.",
  reconciliation_required:
    "Provide a signed provider outcome for each listed attempt.",
  invalid_reconciliation:
    "The signed outcomes could not be verified for this run.",
  no_remaining_tasks: "Every task has a completed result.",
  unsupported_source:
    "This run's source is outside the supported recovery scope.",
  unsupported_graph:
    "This workflow shape or transition is outside the supported recovery scope.",
  failure_before_dispatch:
    "The workflow failed before it created a task execution to retry.",
  incomplete_attempts:
    "Attune could not verify the complete task attempt history.",
  unavailable_binding:
    "The original workflow or action release is unavailable.",
  unavailable_values:
    "The original inputs, completed results, or published variables could not be safely reused.",
  authority_unavailable:
    "Confirmation requires an authorized operator and current execute authority for the original owner.",
  already_admitted: "A recovery has already been admitted for this run.",
  wrong_task: "Recovery must start at the task identified by the preview.",
  evidence_not_visible:
    "The execution records needed to confirm recovery are unavailable to this identity.",
};

export default function WorkflowRecoveryDialog({
  executionId,
  cancelled = false,
  onClose,
}: {
  executionId: number;
  cancelled?: boolean;
  onClose: () => void;
}) {
  const title = useId();
  const dialog = useRef<HTMLDialogElement>(null);
  const [confirming, setConfirming] = useState(false);
  const [statementInput, setStatementInput] = useState("");
  const [submission, setSubmission] = useState({
    revision: 0,
    statements: [] as string[],
  });
  const queryClient = useQueryClient();
  const previewKey = [
    "executions",
    executionId,
    "workflow-recovery-preview",
    title,
  ];
  const enteredStatements = statementInput.split(/\s+/).filter(Boolean);
  const evidenceEdited =
    enteredStatements.join("\n") !== submission.statements.join("\n");
  const preview = useQuery({
    queryKey: [...previewKey, submission.revision],
    queryFn: () =>
      ExecutionsService.previewWorkflowRecovery({
        id: executionId,
        requestBody: submission.statements.length
          ? { reconciliation: submission.statements }
          : {},
      }),
    refetchOnWindowFocus: false,
    retry: false,
    placeholderData: keepPreviousData,
  });

  useEffect(() => {
    const element = dialog.current;
    if (!element) return;
    if (element.showModal) element.showModal();
    else element.open = true;
    return () => {
      if (element.close) element.close();
      else element.open = false;
    };
  }, []);

  const data = preview.data?.data;
  const initialPreview = queryClient.getQueryData<{
    data: WorkflowRecoveryPreview;
  }>([...previewKey, 0]);
  const challenges = data?.reconciliation_challenges?.length
    ? data.reconciliation_challenges
    : (initialPreview?.data.reconciliation_challenges ?? []);
  const reissuesApproval = (
    initialPreview?.data ?? data
  )?.uncertain_attempts.some(
    (attempt) => attempt.reason === "approval_request_reissued",
  );
  return (
    <dialog
      ref={dialog}
      aria-labelledby={title}
      className="w-full max-w-2xl max-h-[85vh] rounded-lg bg-white p-6 shadow-xl backdrop:bg-slate-900/50"
      onCancel={(event) => {
        event.preventDefault();
        if (!confirming) onClose();
      }}
    >
      <h2 id={title} className="text-xl font-semibold text-gray-900">
        {cancelled
          ? "Continue cancelled workflow"
          : "Retry failed work using completed results"}
      </h2>
      {preview.isPending && (
        <p role="status" className="mt-4">
          Checking recovery eligibility…
        </p>
      )}
      {preview.isError && (
        <p role="alert" className="mt-4 text-red-700">
          The recovery preview could not be loaded.
        </p>
      )}
      {data && (challenges.length > 0 || submission.revision > 0) && (
        <form
          className="mt-4 space-y-2 text-sm"
          onSubmit={(event) => {
            event.preventDefault();
            setSubmission(({ revision }) => ({
              revision: revision + 1,
              statements: enteredStatements,
            }));
          }}
        >
          {reissuesApproval && (
            <p>
              Each listed attempt needs a signed <code>not_applied</code>{" "}
              outcome. The guarded action will wait for a new approval.
            </p>
          )}
          {!data.preview_token &&
            challenges.map((challenge) => (
              <p key={challenge.execution_id} className="break-all">
                Attempt #{challenge.execution_id}
                {challenge.item_index != null &&
                  ` · Item or batch ${challenge.item_index + 1}`}{" "}
                · {challenge.account} · {challenge.operation}
                <br />
                Challenge <code>{challenge.challenge}</code>
              </p>
            ))}
          <label className="block">
            Signed provider outcomes
            <textarea
              className="mt-1 block w-full rounded border p-2 font-mono"
              value={statementInput}
              rows={3}
              disabled={confirming}
              onChange={(event) => setStatementInput(event.target.value)}
            />
          </label>
          <button
            type="submit"
            className="rounded border px-3 py-1.5"
            disabled={
              preview.isFetching || confirming || !statementInput.trim()
            }
          >
            Verify outcomes
          </button>
        </form>
      )}
      {data && (
        <RecoveryConfirmation
          key={data.preview_token ?? data.unavailable_reason}
          executionId={executionId}
          cancelled={cancelled}
          data={data}
          statements={submission.statements}
          evidenceEdited={evidenceEdited}
          onClose={onClose}
          onPendingChange={setConfirming}
          onRefresh={() => void preview.refetch()}
          refreshing={preview.isFetching}
        />
      )}
      {!data && (
        <div className="mt-6 flex justify-end gap-3">
          <button
            type="button"
            className="rounded border px-4 py-2"
            onClick={onClose}
          >
            Close
          </button>
          {preview.isError && (
            <button
              type="button"
              className="rounded border px-4 py-2"
              onClick={() => void preview.refetch()}
            >
              Refresh preview
            </button>
          )}
        </div>
      )}
    </dialog>
  );
}

function RecoveryConfirmation({
  executionId,
  cancelled,
  data,
  statements,
  evidenceEdited,
  onClose,
  onPendingChange,
  onRefresh,
  refreshing,
}: {
  executionId: number;
  cancelled: boolean;
  data: WorkflowRecoveryPreview;
  statements: string[];
  evidenceEdited: boolean;
  onClose: () => void;
  onPendingChange: (pending: boolean) => void;
  onRefresh: () => void;
  refreshing: boolean;
}) {
  const queryClient = useQueryClient();
  const navigate = useNavigate();
  const [acknowledged, setAcknowledged] = useState(false);
  const retryAttempts = data.uncertain_attempts.filter(
    (attempt) => attempt.will_retry_task,
  );
  const completesWorkflow = data.tasks.some(
    (task) => task.task === data.selected_task && task.externally_verified,
  );
  const startingTasks = data.tasks.filter(
    (task) => task.startup_retry_count != null,
  );
  const confirm = useMutation({
    mutationFn: () => {
      if (!data.preview_token || !data.idempotency_key || !data.selected_task) {
        throw new Error("Refresh the recovery preview before confirming.");
      }
      return ExecutionsService.confirmWorkflowRecovery({
        id: executionId,
        requestBody: {
          task: data.selected_task,
          preview_token: data.preview_token,
          idempotency_key: data.idempotency_key,
          acknowledged_attempts: retryAttempts.map(
            (attempt) => attempt.execution_id,
          ),
          ...(statements.length ? { reconciliation: statements } : {}),
        },
      });
    },
    onMutate: () => onPendingChange(true),
    onSettled: () => onPendingChange(false),
    onSuccess: async (response) => {
      const lineage = await queryClient
        .fetchQuery({
          queryKey: workflowRecoveryLineageKey(executionId),
          queryFn: () =>
            ExecutionsService.getWorkflowRecoveryLineage({ id: executionId }),
          retry: false,
          staleTime: 0,
        })
        .catch(() => undefined);
      if (lineage?.data.recovered_by === response.data.execution_id) {
        onClose();
        navigate(`/executions/${response.data.execution_id}`);
      }
    },
  });

  if (confirm.isSuccess) {
    return (
      <div className="mt-4 space-y-5 text-sm text-gray-700">
        <p role="status">
          Recovery #{confirm.data.data.execution_id} was admitted.
        </p>
        <div className="flex justify-end">
          <button
            type="button"
            className="rounded border px-4 py-2"
            onClick={onClose}
          >
            Close
          </button>
        </div>
      </div>
    );
  }

  return (
    <div className="mt-4 space-y-5 text-sm text-gray-700">
      {data.unavailable_reason && (
        <div
          role="status"
          className="rounded-md bg-amber-50 p-3 text-amber-900"
        >
          {unavailableReasons[data.unavailable_reason] ??
            "This run is ineligible for recovery."}{" "}
          Re-Run starts from the beginning and can repeat completed work.
        </div>
      )}
      {data.selected_task && (
        <>
          {completesWorkflow ? (
            <p>
              The linked run will render the workflow output using the verified
              result.
            </p>
          ) : (
            (cancelled || startingTasks.length > 1) && (
              <p>
                A new linked run will start at{" "}
                <strong>
                  {startingTasks.length > 0
                    ? startingTasks.map((task) => task.task).join(", ")
                    : data.selected_task}
                </strong>
                .
              </p>
            )
          )}
          <p>
            Recovery uses workflow release #{data.workflow_release_id} and its
            saved inputs. Tasks read live dependencies when they run.
            {data.active_release_id &&
              data.active_release_id !== data.workflow_release_id && (
                <> The active pack release is #{data.active_release_id}.</>
              )}
          </p>
          {data.queue_lease_expires_at && (
            <p>
              The first task must be admitted before the queue lease expires at{" "}
              <time dateTime={data.queue_lease_expires_at}>
                {new Date(data.queue_lease_expires_at).toLocaleString()}
              </time>
              .
            </p>
          )}
          {data.reused_input_paths.length > 0 && (
            <p>
              Saved input paths{" "}
              <span className="font-mono">
                {data.reused_input_paths.join(", ")}
              </span>
            </p>
          )}
          <ol className="divide-y rounded-md border">
            {data.tasks.map((task) => (
              <li key={task.task} className="space-y-1 px-3 py-2">
                <p>
                  <strong>{task.task}</strong>{" "}
                  <span className="text-gray-600">
                    {task.externally_verified
                      ? "· Use verified provider result"
                      : task.reused_execution_id != null
                        ? "· Reuse completed result"
                        : task.startup_retry_count != null ||
                            task.task === data.selected_task
                          ? "· Runs at startup"
                          : "· Remaining task"}
                  </span>
                </p>
                <p className="text-xs">
                  {task.action_ref} · Release #{task.release_id}
                  {task.startup_batch_count != null && (
                    <> · {task.startup_batch_count} item or batch executions</>
                  )}
                  {(task.reused_batch_count ?? 0) > 0 && (
                    <>
                      {" "}
                      · Skip {task.reused_batch_count} completed items or
                      batches
                    </>
                  )}
                  {task.startup_retry_count != null && (
                    <>
                      {" "}
                      · Up to {task.startup_retry_count + 1} attempts
                      {task.startup_batch_count != null && " each"}
                    </>
                  )}
                </p>
                {task.reused_execution_id != null && (
                  <p>
                    <Link
                      target="_blank"
                      rel="noreferrer"
                      to={`/executions/${task.reused_execution_id}`}
                      className="text-blue-700 underline"
                    >
                      {task.externally_verified
                        ? "View attempt"
                        : "View result"}{" "}
                      #{task.reused_execution_id}
                    </Link>
                    {task.output_paths.length > 0 && (
                      <>
                        {" "}
                        ·{" "}
                        <span className="font-mono">
                          {task.output_paths.join(", ")}
                        </span>
                      </>
                    )}
                  </p>
                )}
                {task.transition_execution_id != null && (
                  <p>
                    <Link
                      target="_blank"
                      rel="noreferrer"
                      to={`/executions/${task.transition_execution_id}`}
                      className="text-blue-700 underline"
                    >
                      {task.externally_verified
                        ? "View transition attempt"
                        : "View transition result"}{" "}
                      #{task.transition_execution_id}
                    </Link>
                    {!!task.transition_output_paths?.length && (
                      <>
                        {" "}
                        ·{" "}
                        <span className="font-mono">
                          {task.transition_output_paths.join(", ")}
                        </span>
                      </>
                    )}
                  </p>
                )}
              </li>
            ))}
          </ol>
          <p>
            {!completesWorkflow && startingTasks.length === 0 && (
              <>
                The selected task can make up to {(data.retry_count ?? 0) + 1}{" "}
                attempts under its original retry policy.{" "}
              </>
            )}
            Each run can have one direct recovery. If the linked run fails or is
            cancelled, preview recovery from that run.
          </p>
        </>
      )}
      {data.uncertain_attempts.length > 0 && (
        <section className="space-y-2 rounded-md border border-amber-200 bg-amber-50 p-3 text-amber-950">
          <h3 className="font-semibold">Attempts that may have taken effect</h3>
          <ul className="space-y-1">
            {data.uncertain_attempts.map((attempt) => (
              <li key={attempt.execution_id}>
                <Link
                  target="_blank"
                  rel="noreferrer"
                  to={`/executions/${attempt.execution_id}`}
                  className="underline"
                >
                  {attempt.task}
                  {attempt.item_index != null &&
                    ` item or batch ${attempt.item_index + 1}`}{" "}
                  #{attempt.execution_id}
                </Link>{" "}
                · {attempt.status} ·{" "}
                {new Date(attempt.updated).toLocaleString()} ·{" "}
                {attempt.reason === "approval_request_reissued"
                  ? attempt.will_retry_task
                    ? "The action will run again to request a fresh approval"
                    : "An earlier approval request was reissued"
                  : attempt.reason === "timed_out"
                    ? "A remote service may have accepted the request"
                    : attempt.reason === "abandoned"
                      ? "Completion could not be verified"
                      : "The action may have produced effects before it stopped"}{" "}
                ·{" "}
                {attempt.will_retry_task
                  ? attempt.item_index != null
                    ? "This item or batch will run again"
                    : "Task will run again"
                  : "Task result will be reused"}
              </li>
            ))}
          </ul>
          {data.preview_token && retryAttempts.length > 0 && (
            <label className="flex items-start gap-2">
              <input
                type="checkbox"
                className="mt-1"
                checked={acknowledged}
                onChange={(event) => setAcknowledged(event.target.checked)}
              />
              I’ve checked the possible external effects and want to start
              recovery.
            </label>
          )}
        </section>
      )}
      {confirm.isError && (
        <p role="alert" className="text-red-700">
          The recovery could not be confirmed. Retry to check for an existing
          admission, or refresh the preview.
        </p>
      )}
      <div className="flex flex-wrap justify-end gap-3">
        <button
          type="button"
          className="rounded border px-4 py-2"
          onClick={onClose}
          disabled={confirm.isPending}
        >
          Close
        </button>
        {(confirm.isError || data.unavailable_reason) && (
          <button
            type="button"
            className="rounded border px-4 py-2"
            onClick={onRefresh}
            disabled={confirm.isPending || refreshing}
          >
            Refresh preview
          </button>
        )}
        {data.preview_token && (
          <button
            type="button"
            onClick={() => confirm.mutate()}
            disabled={
              confirm.isPending ||
              refreshing ||
              evidenceEdited ||
              (retryAttempts.length > 0 && !acknowledged)
            }
            className="rounded bg-blue-600 px-4 py-2 font-medium text-white disabled:opacity-50"
          >
            {confirm.isPending
              ? "Starting recovery…"
              : cancelled
                ? "Continue workflow"
                : "Start recovery"}
          </button>
        )}
      </div>
    </div>
  );
}
