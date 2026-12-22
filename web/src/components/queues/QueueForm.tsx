import { useState } from "react";
import { useNavigate } from "react-router-dom";
import { useAction, useActions } from "@/hooks/useActions";
import { QueuesService } from "@/api/services/QueuesService";
import { usePacks } from "@/hooks/usePacks";
import { useCreateQueue, useUpdateQueue } from "@/hooks/useQueues";
import ParamSchemaForm, {
  validateParamSchema,
  type ParamSchema,
} from "@/components/common/ParamSchemaForm";
import SchemaBuilder from "@/components/common/SchemaBuilder";
import SearchableSelect from "@/components/common/SearchableSelect";
import { combineRefs, extractLocalRef, labelToRef } from "@/lib/format-utils";
import {
  WorkQueueBatchMode,
  WorkQueueUpdateStrategy,
  ReferenceVisibility,
  type JsonValue,
  type WorkQueueResponse,
} from "@/api/queues";
import { parseQueueConfig } from "./queueUtils";

// Mirrors the backend's 64 KiB budget for execution membership IDs.
const QUEUE_EXECUTION_ITEM_LIMIT = (64 * 1024) / 8;

interface QueueFormProps {
  initialData?: WorkQueueResponse;
  isEditing?: boolean;
}

type PermissionOverrideMode = "inherit" | "none" | "custom";
type TunableSource = "literal" | "pack_config" | "keystore";
type JsonObject = Record<string, JsonValue>;
type FlatSchema = Record<string, Record<string, unknown>>;
const EMPTY_PARAM_SCHEMA: ParamSchema = {};

function getErrorMessage(error: unknown, fallback: string): string {
  const maybeAxios = error as {
    response?: { data?: { error?: string; message?: string } };
    body?: { error?: string };
  };
  return (
    maybeAxios.response?.data?.error ||
    maybeAxios.response?.data?.message ||
    maybeAxios.body?.error ||
    (error instanceof Error ? error.message : fallback)
  );
}

function asJsonObject(value: JsonValue | null | undefined): JsonObject {
  if (value && typeof value === "object" && !Array.isArray(value)) {
    return value as JsonObject;
  }
  return {};
}

function asFlatSchema(value: JsonValue | null | undefined): FlatSchema {
  if (value && typeof value === "object" && !Array.isArray(value)) {
    return value as FlatSchema;
  }
  return {};
}

function valueToInput(value: JsonValue | undefined): string {
  if (value === undefined || value === null) {
    return "";
  }
  return typeof value === "object" ? JSON.stringify(value) : String(value);
}

function parseOptionalPositiveInteger(
  label: string,
  raw: string,
  required = false,
): number | undefined {
  const trimmed = raw.trim();
  if (!trimmed) {
    if (required) {
      throw new Error(`${label} is required`);
    }
    return undefined;
  }

  const parsed = Number(trimmed);
  if (!Number.isInteger(parsed) || parsed <= 0) {
    throw new Error(`${label} must be a positive integer`);
  }
  return parsed;
}

function parseOptionalNonNegativeInteger(
  label: string,
  raw: string,
): number | undefined {
  const trimmed = raw.trim();
  if (!trimmed) {
    return undefined;
  }

  const parsed = Number(trimmed);
  if (!Number.isInteger(parsed) || parsed < 0) {
    throw new Error(`${label} must be a non-negative integer`);
  }
  return parsed;
}

export default function QueueForm({
  initialData,
  isEditing = false,
}: QueueFormProps) {
  const navigate = useNavigate();
  const createQueue = useCreateQueue();
  const updateQueue = useUpdateQueue();

  const { data: packsData } = usePacks({ pageSize: 1000 });
  const packs = packsData?.items ?? [];
  const [packId, setPackId] = useState(() => initialData?.pack ?? 0);
  const selectedPack = packs.find((pack) => pack.id === packId);
  const [localRef, setLocalRef] = useState(() =>
    initialData?.ref
      ? extractLocalRef(initialData.ref, initialData.pack_ref ?? undefined)
      : "",
  );
  const [label, setLabel] = useState(() => initialData?.label ?? "");
  const [description, setDescription] = useState(
    () => initialData?.description ?? "",
  );
  const [dispatchActionRef, setDispatchActionRef] = useState(
    () => initialData?.dispatch_action_ref ?? "",
  );
  const [traceTagTemplate, setTraceTagTemplate] = useState(
    () => initialData?.trace_tag_template ?? "",
  );
  const { data: actionsData } = useActions({
    page: 1,
    pageSize: 200,
    referencingPackRef: selectedPack?.ref,
  });
  const { data: selectedActionData, isFetching: isFetchingSelectedAction } =
    useAction(dispatchActionRef);
  const [enabled, setEnabled] = useState(() => initialData?.enabled ?? true);
  const [acceptingNewItems, setAcceptingNewItems] = useState(
    () => initialData?.accepting_new_items ?? true,
  );
  const [referenceVisibility, setReferenceVisibility] =
    useState<ReferenceVisibility>(
      () => initialData?.reference_visibility ?? ReferenceVisibility.PUBLIC,
    );
  const [referenceAllowedPackRefs, setReferenceAllowedPackRefs] = useState(() =>
    (initialData?.reference_allowed_pack_refs ?? []).join("\n"),
  );
  const [defaultPriority, setDefaultPriority] = useState(
    () => initialData?.default_priority ?? 10,
  );
  const [allowPendingUpdate, setAllowPendingUpdate] = useState(
    () => initialData?.allow_pending_update ?? false,
  );
  const [updateStrategy, setUpdateStrategy] = useState<WorkQueueUpdateStrategy>(
    () => initialData?.update_strategy ?? WorkQueueUpdateStrategy.REPLACE,
  );
  const [batchMode, setBatchMode] = useState<WorkQueueBatchMode>(
    () => initialData?.batch_mode ?? WorkQueueBatchMode.SINGLE,
  );
  const [itemSchema, setItemSchema] = useState<FlatSchema>(() =>
    asFlatSchema(initialData?.item_schema),
  );
  const [actionParams, setActionParams] = useState<JsonObject>(() =>
    asJsonObject(initialData?.action_params),
  );
  const initialPermissionSetRefs = initialData?.permission_set_refs ?? null;
  const [permissionMode, setPermissionMode] = useState<PermissionOverrideMode>(
    initialPermissionSetRefs === null
      ? "inherit"
      : initialPermissionSetRefs.length === 0
        ? "none"
        : "custom",
  );
  const [permissionSetRefsInput, setPermissionSetRefsInput] = useState(
    () => initialPermissionSetRefs?.join(", ") ?? "",
  );
  const initialQueueConfig = parseQueueConfig(initialData?.config);
  const [bulkActionRef, setBulkActionRef] = useState(
    () => initialQueueConfig.dispatch?.bulk?.action_ref ?? "",
  );
  const [bulkThreshold, setBulkThreshold] = useState(() =>
    String(initialQueueConfig.dispatch?.bulk?.threshold ?? ""),
  );
  const [bulkDelivery, setBulkDelivery] = useState<"inline" | "api">(
    () => initialQueueConfig.dispatch?.bulk?.delivery ?? "inline",
  );
  const [bulkRunSize, setBulkRunSize] = useState(() =>
    String(initialQueueConfig.dispatch?.bulk?.max_items_per_run ?? ""),
  );
  const [bulkPermissionCheck, setBulkPermissionCheck] = useState<{
    key: string;
    message: string;
    ok: boolean;
  } | null>(null);
  const [checkingBulkPermissions, setCheckingBulkPermissions] = useState(false);
  const [bulkActionParams, setBulkActionParams] = useState<JsonObject | null>(
    () => {
      const params = asJsonObject(
        initialQueueConfig.dispatch?.bulk?.action_params,
      );
      return Object.keys(params).length ? params : null;
    },
  );
  const [bulkActionParamFieldErrors, setBulkActionParamFieldErrors] = useState<
    Record<string, string>
  >({});
  const { data: bulkActionData, isFetching: isFetchingBulkAction } =
    useAction(bulkActionRef);
  const permissionSetRefs =
    permissionMode === "custom"
      ? permissionSetRefsInput
          .split(",")
          .map((ref) => ref.trim())
          .filter(Boolean)
      : permissionMode === "none"
        ? []
        : null;
  const bulkPermissionRefs =
    permissionSetRefs ??
    bulkActionData?.data?.default_execution_permission_set_refs ??
    [];
  const fullRef = selectedPack
    ? combineRefs(selectedPack.ref, localRef.trim())
    : initialData?.ref || localRef.trim();
  const bulkPermissionRequest = {
    queue_ref: fullRef,
    action_ref: bulkActionRef,
    pack_ref: selectedPack?.ref ?? initialData?.pack_ref,
    permission_set_refs: permissionSetRefs,
    reference_visibility: referenceVisibility,
    reference_allowed_pack_refs: referenceAllowedPackRefs
      .split(/[\s,]+/)
      .filter(Boolean),
  };
  const bulkPermissionKey = JSON.stringify(bulkPermissionRequest);
  const currentBulkPermissionCheck =
    bulkPermissionCheck?.key === bulkPermissionKey ? bulkPermissionCheck : null;

  async function checkBulkPermissions() {
    setCheckingBulkPermissions(true);
    try {
      const { data } = await QueuesService.previewBulkPermissions({
        requestBody: bulkPermissionRequest,
      });
      setBulkPermissionCheck({
        key: bulkPermissionKey,
        ok: data.missing.length === 0,
        message:
          data.missing.length === 0
            ? "The selected permission sets cover queue item reads and updates."
            : `Missing ${data.missing.join(" and ")} on this queue.`,
      });
    } catch (error) {
      setBulkPermissionCheck({
        key: bulkPermissionKey,
        ok: false,
        message: getErrorMessage(
          error,
          "Could not check bulk action permissions",
        ),
      });
    } finally {
      setCheckingBulkPermissions(false);
    }
  }
  const [separateRequesters, setSeparateRequesters] = useState(
    () => initialQueueConfig.dispatch?.separate_requesters === true,
  );
  const initialConcurrency = initialQueueConfig.dispatch?.concurrency;
  const initialBatchSize = initialQueueConfig.dispatch?.batch_size;
  const [advancedConfigOpen, setAdvancedConfigOpen] = useState(false);
  const [concurrencySource, setConcurrencySource] = useState<TunableSource>(
    () => initialConcurrency?.source ?? "literal",
  );
  const [concurrencyValue, setConcurrencyValue] = useState(() =>
    valueToInput(initialConcurrency?.value ?? 1),
  );
  const [concurrencyPath, setConcurrencyPath] = useState(
    () => initialConcurrency?.path ?? "",
  );
  const [concurrencyKeyRef, setConcurrencyKeyRef] = useState(
    () => initialConcurrency?.key_ref ?? "",
  );
  const [concurrencyFallback, setConcurrencyFallback] = useState(() =>
    valueToInput(initialConcurrency?.fallback),
  );
  const [batchSizeSource, setBatchSizeSource] = useState<TunableSource>(
    () => initialBatchSize?.source ?? "literal",
  );
  const [batchSizeValue, setBatchSizeValue] = useState(() =>
    valueToInput(initialBatchSize?.value ?? 1),
  );
  const [batchSizePath, setBatchSizePath] = useState(
    () => initialBatchSize?.path ?? "",
  );
  const [batchSizeKeyRef, setBatchSizeKeyRef] = useState(
    () => initialBatchSize?.key_ref ?? "",
  );
  const [batchSizeFallback, setBatchSizeFallback] = useState(() =>
    valueToInput(initialBatchSize?.fallback),
  );
  const [ackContractVersion, setAckContractVersion] = useState(() =>
    initialQueueConfig.ack_contract?.version !== undefined
      ? String(initialQueueConfig.ack_contract.version)
      : "1",
  );
  const [coalescingEnabled, setCoalescingEnabled] = useState(
    () => initialQueueConfig.dispatch?.coalescing?.enabled ?? false,
  );
  const [interExecutionDelaySeconds, setInterExecutionDelaySeconds] = useState(
    () =>
      initialQueueConfig.dispatch?.inter_execution_delay_seconds !== undefined
        ? String(initialQueueConfig.dispatch.inter_execution_delay_seconds)
        : "",
  );
  const [retryLimit, setRetryLimit] = useState(() =>
    initialQueueConfig.dispatch?.retry_limit !== undefined
      ? String(initialQueueConfig.dispatch.retry_limit)
      : "",
  );
  const [coalescingGroupByPath, setCoalescingGroupByPath] = useState(
    () => initialQueueConfig.dispatch?.coalescing?.group_by_path ?? "",
  );
  const [coalescingAcrossPriorities, setCoalescingAcrossPriorities] = useState(
    () => initialQueueConfig.dispatch?.coalescing?.across_priorities ?? false,
  );
  const [errors, setErrors] = useState<Record<string, string>>({});
  const [actionParamFieldErrors, setActionParamFieldErrors] = useState<
    Record<string, string>
  >({});
  const isImmutableStrategy =
    updateStrategy === WorkQueueUpdateStrategy.IMMUTABLE;
  const effectiveAllowPendingUpdate = isImmutableStrategy
    ? false
    : allowPendingUpdate;

  const buildTunableConfig = (
    label: string,
    source: TunableSource,
    literalValue: string,
    path: string,
    keyRef: string,
    fallback: string,
  ): JsonObject => {
    const tunable: JsonObject = { source };

    if (source === "literal") {
      const parsedValue = parseOptionalPositiveInteger(
        label,
        literalValue,
        true,
      );
      if (parsedValue === undefined) {
        throw new Error(`${label} is required`);
      }
      tunable.value = parsedValue;
      return tunable;
    }

    if (source === "pack_config") {
      if (!path.trim()) {
        throw new Error(`${label} pack config path is required`);
      }
      tunable.path = path.trim();
    }

    if (source === "keystore") {
      if (!keyRef.trim()) {
        throw new Error(`${label} key ref is required`);
      }
      tunable.key_ref = keyRef.trim();
      if (path.trim()) {
        tunable.path = path.trim();
      }
    }

    const parsedFallback = parseOptionalPositiveInteger(
      `${label} fallback`,
      fallback,
    );
    if (parsedFallback !== undefined) {
      tunable.fallback = parsedFallback;
    }

    return tunable;
  };

  const buildQueueConfig = (): JsonObject => {
    const dispatch: JsonObject = {
      separate_requesters: separateRequesters,
      concurrency: buildTunableConfig(
        "Concurrency",
        concurrencySource,
        concurrencyValue,
        concurrencyPath,
        concurrencyKeyRef,
        concurrencyFallback,
      ),
    };

    if (bulkActionRef) {
      if (bulkActionRef === dispatchActionRef) {
        throw new Error("Choose a different action for bulk dispatch");
      }
      const threshold = Number(bulkThreshold);
      const runSize =
        bulkDelivery === "api" && bulkRunSize.trim()
          ? Number(bulkRunSize)
          : undefined;
      if (
        runSize !== undefined &&
        (!Number.isInteger(runSize) ||
          runSize < 1 ||
          runSize > QUEUE_EXECUTION_ITEM_LIMIT)
      ) {
        throw new Error(
          `Items per bulk run must be between 1 and ${QUEUE_EXECUTION_ITEM_LIMIT.toLocaleString()}`,
        );
      }
      if (
        !Number.isInteger(threshold) ||
        threshold < 1 ||
        threshold > 4294967295
      ) {
        throw new Error(
          "Bulk dispatch threshold must be between 1 and 4294967295",
        );
      }
      if (threshold > 256 && runSize === undefined) {
        throw new Error("Set items per bulk run for thresholds above 256");
      }
      dispatch.bulk = {
        action_ref: bulkActionRef,
        threshold,
        ...(bulkDelivery === "api" ? { delivery: bulkDelivery } : {}),
        ...(runSize !== undefined ? { max_items_per_run: runSize } : {}),
        ...(bulkActionParams && Object.keys(bulkActionParams).length
          ? { action_params: bulkActionParams }
          : {}),
      };
    }

    if (batchMode === WorkQueueBatchMode.BATCH) {
      dispatch.batch_size = buildTunableConfig(
        "Batch size",
        batchSizeSource,
        batchSizeValue,
        batchSizePath,
        batchSizeKeyRef,
        batchSizeFallback,
      );
    }

    const parsedRetryLimit = parseOptionalNonNegativeInteger(
      "Retry limit",
      retryLimit,
    );
    if (parsedRetryLimit !== undefined) {
      dispatch.retry_limit = parsedRetryLimit;
    }

    const parsedDelay = parseOptionalNonNegativeInteger(
      "Sequential inter-execution delay",
      interExecutionDelaySeconds,
    );
    if (parsedDelay !== undefined) {
      dispatch.inter_execution_delay_seconds = parsedDelay;
    }

    if (
      batchMode === WorkQueueBatchMode.BATCH &&
      (coalescingEnabled ||
        coalescingGroupByPath.trim() ||
        coalescingAcrossPriorities)
    ) {
      if (coalescingEnabled && !coalescingGroupByPath.trim()) {
        throw new Error(
          "Group by payload path is required when coalescing is enabled",
        );
      }
      dispatch.coalescing = {
        enabled: coalescingEnabled,
        across_priorities: coalescingAcrossPriorities,
        ...(coalescingGroupByPath.trim()
          ? { group_by_path: coalescingGroupByPath.trim() }
          : {}),
      };
    }

    const parsedAckContractVersion = parseOptionalPositiveInteger(
      "Ack contract version",
      ackContractVersion,
      true,
    );
    if (parsedAckContractVersion === undefined) {
      throw new Error("Ack contract version is required");
    }

    return {
      dispatch,
      ack_contract: { version: parsedAckContractVersion },
    };
  };

  const actions = actionsData?.items ?? [];
  const actionOptions =
    initialData?.dispatch_action_ref &&
    !actions.some((action) => action.ref === initialData.dispatch_action_ref)
      ? [
          {
            id: -1,
            ref: initialData.dispatch_action_ref,
            label: initialData.dispatch_action_ref,
          },
          ...actions,
        ]
      : actions;

  const isSubmitting = createQueue.isPending || updateQueue.isPending;
  const selectedDispatchAction = actionOptions.find(
    (action) => action.ref === dispatchActionRef,
  );
  const dispatchActionParamSchema: ParamSchema =
    (selectedActionData?.data?.param_schema as ParamSchema | null) ||
    EMPTY_PARAM_SCHEMA;
  const bulkActionParamSchema: ParamSchema =
    (bulkActionData?.data?.param_schema as ParamSchema | null) ||
    EMPTY_PARAM_SCHEMA;

  const handleSubmit = async (event: React.FormEvent) => {
    event.preventDefault();

    const nextErrors: Record<string, string> = {};
    if (!localRef.trim() && !isEditing) {
      nextErrors.ref = "Queue ref is required";
    }
    if (!selectedPack && !isEditing) {
      nextErrors.pack = "Pack is required";
    }
    if (!label.trim()) {
      nextErrors.label = "Label is required";
    }
    if (!dispatchActionRef.trim()) {
      nextErrors.dispatch_action_ref = "Dispatch action is required";
    }
    const allowedPackRefs = referenceAllowedPackRefs
      .split(/\r?\n|,/)
      .map((packRef) => packRef.trim())
      .filter(Boolean);
    if (
      referenceVisibility !== ReferenceVisibility.RESTRICTED &&
      allowedPackRefs.length > 0
    ) {
      nextErrors.reference_allowed_pack_refs =
        "Allowed pack refs can only be set when visibility is restricted";
    }

    const nextActionParamFieldErrors = validateParamSchema(
      dispatchActionParamSchema,
      actionParams,
      true,
    );
    if (Object.keys(nextActionParamFieldErrors).length > 0) {
      nextErrors.action_params = "Fix the highlighted action parameters";
    }

    const nextBulkActionParamFieldErrors =
      bulkActionRef && bulkActionParams && Object.keys(bulkActionParams).length
        ? validateParamSchema(bulkActionParamSchema, bulkActionParams, true)
        : {};
    if (Object.keys(nextBulkActionParamFieldErrors).length > 0) {
      nextErrors.bulk_action_params =
        "Fix the highlighted bulk action parameters";
    }

    let parsedConfig: JsonObject | undefined;
    try {
      parsedConfig = buildQueueConfig();
    } catch (error) {
      nextErrors.config =
        error instanceof Error ? error.message : "Queue config is invalid";
      setAdvancedConfigOpen(true);
    }

    if (Object.keys(nextErrors).length > 0) {
      setErrors(nextErrors);
      setActionParamFieldErrors(nextActionParamFieldErrors);
      setBulkActionParamFieldErrors(nextBulkActionParamFieldErrors);
      return;
    }

    setActionParamFieldErrors({});
    setBulkActionParamFieldErrors({});

    try {
      if (isEditing && initialData) {
        await updateQueue.mutateAsync({
          ref: initialData.ref,
          data: {
            label: label.trim(),
            description: description.trim()
              ? { op: "set", value: description.trim() }
              : { op: "clear" },
            enabled,
            accepting_new_items: acceptingNewItems,
            dispatch_action_ref: dispatchActionRef,
            trace_tag_template: traceTagTemplate.trim() || null,
            default_priority: defaultPriority,
            allow_pending_update: effectiveAllowPendingUpdate,
            update_strategy: updateStrategy,
            batch_mode: batchMode,
            item_schema: itemSchema as JsonValue,
            action_params: actionParams,
            permission_set_refs: permissionSetRefs,
            config: parsedConfig,
            reference_visibility: referenceVisibility,
            reference_allowed_pack_refs: allowedPackRefs,
          },
        });
        navigate(`/queues/${encodeURIComponent(initialData.ref)}`);
        return;
      }

      const response = await createQueue.mutateAsync({
        ref: fullRef,
        pack_ref: selectedPack?.ref ?? null,
        label: label.trim(),
        description: description.trim() || null,
        enabled,
        accepting_new_items: acceptingNewItems,
        dispatch_action_ref: dispatchActionRef,
        trace_tag_template: traceTagTemplate.trim() || null,
        default_priority: defaultPriority,
        allow_pending_update: effectiveAllowPendingUpdate,
        update_strategy: updateStrategy,
        batch_mode: batchMode,
        item_schema: itemSchema as JsonValue,
        action_params: actionParams,
        ...(permissionSetRefs === null
          ? {}
          : { permission_set_refs: permissionSetRefs }),
        config: parsedConfig,
        reference_visibility: referenceVisibility,
        reference_allowed_pack_refs: allowedPackRefs,
      });
      navigate(`/queues/${encodeURIComponent(response.data.ref)}`);
    } catch (error) {
      setErrors({
        submit: getErrorMessage(error, "Failed to save queue"),
      });
    }
  };

  const renderTunableControls = ({
    label,
    description,
    source,
    setSource,
    value,
    setValue,
    path,
    setPath,
    keyRef,
    setKeyRef,
    fallback,
    setFallback,
  }: {
    label: string;
    description: string;
    source: TunableSource;
    setSource: (value: TunableSource) => void;
    value: string;
    setValue: (value: string) => void;
    path: string;
    setPath: (value: string) => void;
    keyRef: string;
    setKeyRef: (value: string) => void;
    fallback: string;
    setFallback: (value: string) => void;
  }) => (
    <div className="rounded-lg border border-gray-200 p-4 space-y-3">
      <div>
        <h4 className="text-sm font-medium text-gray-900">{label}</h4>
        <p className="mt-1 text-xs text-gray-500">{description}</p>
      </div>

      <div>
        <label className="block text-sm font-medium text-gray-700 mb-1">
          Source
        </label>
        <select
          value={source}
          onChange={(e) => setSource(e.target.value as TunableSource)}
          className="w-full rounded-lg border border-gray-300 px-3 py-2 text-sm"
        >
          <option value="literal">Literal value</option>
          <option value="pack_config">Pack config path</option>
          <option value="keystore">Keystore key</option>
        </select>
      </div>

      {source === "literal" ? (
        <div>
          <label className="block text-sm font-medium text-gray-700 mb-1">
            Value
          </label>
          <input
            type="number"
            min={1}
            step={1}
            value={value}
            onChange={(e) => setValue(e.target.value)}
            className="w-full rounded-lg border border-gray-300 px-3 py-2 text-sm"
          />
        </div>
      ) : (
        <div className="grid gap-3 sm:grid-cols-2">
          {source === "keystore" && (
            <div>
              <label className="block text-sm font-medium text-gray-700 mb-1">
                Key ref
              </label>
              <input
                value={keyRef}
                onChange={(e) => setKeyRef(e.target.value)}
                className="w-full rounded-lg border border-gray-300 px-3 py-2 text-sm"
                placeholder="queue_limits"
              />
            </div>
          )}
          <div>
            <label className="block text-sm font-medium text-gray-700 mb-1">
              {source === "pack_config" ? "Pack config path" : "Value path"}
            </label>
            <input
              value={path}
              onChange={(e) => setPath(e.target.value)}
              className="w-full rounded-lg border border-gray-300 px-3 py-2 text-sm"
              placeholder={
                source === "pack_config" ? "queues.max_workers" : "batch_size"
              }
            />
          </div>
          <div>
            <label className="block text-sm font-medium text-gray-700 mb-1">
              Fallback
            </label>
            <input
              type="number"
              min={1}
              step={1}
              value={fallback}
              onChange={(e) => setFallback(e.target.value)}
              className="w-full rounded-lg border border-gray-300 px-3 py-2 text-sm"
              placeholder="1"
            />
          </div>
        </div>
      )}
    </div>
  );

  return (
    <form onSubmit={handleSubmit} className="space-y-6">
      {errors.submit && (
        <div className="bg-red-50 border border-red-200 rounded-lg p-4 text-sm text-red-700">
          {errors.submit}
        </div>
      )}

      <div className="grid gap-6 lg:grid-cols-2">
        <div className="bg-white rounded-lg shadow p-6 space-y-4">
          <h2 className="text-lg font-semibold text-gray-900">Basics</h2>

          <div>
            <label className="block text-sm font-medium text-gray-700 mb-1">
              Pack
            </label>
            <SearchableSelect
              value={packId}
              onChange={(value) => {
                setPackId(Number(value));
                setDispatchActionRef("");
                setActionParams({});
                setActionParamFieldErrors({});
                setBulkActionRef("");
                setBulkDelivery("inline");
                setBulkRunSize("");
                setBulkActionParams(null);
                setBulkActionParamFieldErrors({});
              }}
              options={packs.map((pack) => ({
                value: pack.id,
                label: `${pack.label} (${pack.ref})`,
              }))}
              placeholder="Select a pack..."
              disabled={isEditing}
              error={!!errors.pack}
            />
            {errors.pack && (
              <p className="mt-1 text-sm text-red-600">{errors.pack}</p>
            )}
          </div>

          <div>
            <label className="block text-sm font-medium text-gray-700 mb-1">
              Label
            </label>
            <input
              value={label}
              onChange={(e) => setLabel(e.target.value)}
              onBlur={() => {
                if (!isEditing && !localRef.trim() && label.trim()) {
                  setLocalRef(labelToRef(label));
                }
              }}
              className="w-full rounded-lg border border-gray-300 px-3 py-2 text-sm"
              placeholder="Manual Review Queue"
            />
            {errors.label && (
              <p className="mt-1 text-sm text-red-600">{errors.label}</p>
            )}
          </div>

          <div>
            <label className="block text-sm font-medium text-gray-700 mb-1">
              Queue Ref
            </label>
            <div className="flex rounded-lg border border-gray-300 focus-within:ring-2 focus-within:ring-blue-500">
              <span className="inline-flex items-center rounded-l-lg border-r border-gray-300 bg-gray-50 px-3 font-mono text-sm text-gray-500">
                {selectedPack?.ref || initialData?.pack_ref || "pack"}.
              </span>
              <input
                value={localRef}
                onChange={(e) => setLocalRef(e.target.value)}
                disabled={isEditing}
                className="min-w-0 flex-1 rounded-r-lg px-3 py-2 font-mono text-sm outline-none disabled:bg-gray-100"
                placeholder="manual_review"
              />
            </div>
            <p className="mt-1 text-xs text-gray-500">
              The full queue ref will be{" "}
              <span className="font-mono">
                {selectedPack?.ref || initialData?.pack_ref || "pack"}.
                {localRef || "manual_review"}
              </span>
              .
            </p>
            {errors.ref && (
              <p className="mt-1 text-sm text-red-600">{errors.ref}</p>
            )}
          </div>

          <div>
            <label className="block text-sm font-medium text-gray-700 mb-1">
              Description
            </label>
            <textarea
              value={description}
              onChange={(e) => setDescription(e.target.value)}
              rows={4}
              className="w-full rounded-lg border border-gray-300 px-3 py-2 text-sm"
              placeholder="Describe what this queue dispatches and who uses it"
            />
          </div>

          <label className="flex items-start gap-3 rounded-lg border border-gray-200 p-4">
            <input
              type="checkbox"
              checked={enabled}
              onChange={(e) => setEnabled(e.target.checked)}
              className="mt-1 h-4 w-4 rounded border-gray-300 text-blue-600 focus:ring-blue-500"
            />
            <span>
              <span className="block text-sm font-medium text-gray-900">
                Executor processing enabled
              </span>
              <span className="block text-sm text-gray-500">
                Disabled queues remain visible but the executor will stop
                dispatching items from them.
              </span>
            </span>
          </label>

          <label className="flex items-start gap-3 rounded-lg border border-gray-200 p-4">
            <input
              type="checkbox"
              checked={acceptingNewItems}
              onChange={(e) => setAcceptingNewItems(e.target.checked)}
              className="mt-1 h-4 w-4 rounded border-gray-300 text-blue-600 focus:ring-blue-500"
            />
            <span>
              <span className="block text-sm font-medium text-gray-900">
                Accept new items
              </span>
              <span className="block text-sm text-gray-500">
                Disable this to reject enqueue requests while keeping current
                items intact.
              </span>
            </span>
          </label>

          <div className="rounded-lg border border-gray-200 p-4 space-y-3">
            <div>
              <label className="block text-sm font-medium text-gray-700 mb-1">
                Queue reference visibility
              </label>
              <select
                value={referenceVisibility}
                onChange={(e) =>
                  setReferenceVisibility(e.target.value as ReferenceVisibility)
                }
                className="w-full rounded-lg border border-gray-300 px-3 py-2 text-sm"
              >
                <option value={ReferenceVisibility.PUBLIC}>
                  Public - any pack may submit items
                </option>
                <option value={ReferenceVisibility.PRIVATE}>
                  Private - only this queue&apos;s pack may submit items
                </option>
                <option value={ReferenceVisibility.RESTRICTED}>
                  Restricted - this pack plus allowed packs may submit items
                </option>
              </select>
              <p className="mt-1 text-xs text-gray-500">
                Visibility controls pack-to-queue targeting and item submission;
                queue-item RBAC still applies.
              </p>
            </div>

            {referenceVisibility === ReferenceVisibility.RESTRICTED && (
              <div>
                <label className="block text-sm font-medium text-gray-700 mb-1">
                  Allowed pack refs
                </label>
                <textarea
                  value={referenceAllowedPackRefs}
                  onChange={(e) => setReferenceAllowedPackRefs(e.target.value)}
                  rows={4}
                  className="w-full rounded-lg border border-gray-300 px-3 py-2 font-mono text-sm"
                  placeholder={"service_pack\nops_pack"}
                />
                <p className="mt-1 text-xs text-gray-500">
                  One pack ref per line, or comma-separated.
                </p>
              </div>
            )}
            {errors.reference_allowed_pack_refs && (
              <p className="text-sm text-red-600">
                {errors.reference_allowed_pack_refs}
              </p>
            )}
          </div>

          <div>
            <SchemaBuilder
              label="Queue item schema"
              value={itemSchema}
              onChange={setItemSchema}
              placeholder={
                '{\n  "order_id": { "type": "integer", "required": true }\n}'
              }
              error={errors.item_schema}
            />
            <p className="mt-1 text-xs text-gray-500">
              Uses the same flat schema format as triggers and is enforced when
              queue items are enqueued or updated.
            </p>
          </div>
        </div>

        <div className="bg-white rounded-lg shadow p-6 space-y-4">
          <h2 className="text-lg font-semibold text-gray-900">
            Dispatch behaviour
          </h2>

          <div>
            <label
              htmlFor="dispatch-action"
              className="block text-sm font-medium text-gray-700 mb-1"
            >
              Dispatch Action
            </label>
            <SearchableSelect
              id="dispatch-action"
              value={dispatchActionRef}
              onChange={(value) => {
                setDispatchActionRef(String(value));
                setActionParams({});
                setActionParamFieldErrors({});
              }}
              options={actionOptions.map((action) => ({
                value: action.ref,
                label:
                  action.label && action.label !== action.ref
                    ? `${action.ref} — ${action.label}`
                    : action.ref,
              }))}
              placeholder="Select an action..."
              error={!!errors.dispatch_action_ref}
            />
            {errors.dispatch_action_ref && (
              <p className="mt-1 text-sm text-red-600">
                {errors.dispatch_action_ref}
              </p>
            )}
          </div>

          <div className="grid gap-4 md:grid-cols-2">
            <div>
              <label
                htmlFor="bulk-dispatch-action"
                className="block text-sm font-medium text-gray-700 mb-1"
              >
                Bulk action
              </label>
              <SearchableSelect
                id="bulk-dispatch-action"
                ariaLabel="Bulk action"
                value={bulkActionRef}
                onChange={(value) => {
                  setBulkActionRef(String(value));
                  setBulkActionParams(null);
                  setBulkActionParamFieldErrors({});
                }}
                options={[
                  ...actionOptions
                    .filter(
                      (action) =>
                        action.ref !== dispatchActionRef ||
                        action.ref === bulkActionRef,
                    )
                    .map((action) => ({
                      value: action.ref,
                      label: action.ref,
                    })),
                  ...(bulkActionRef &&
                  !actionOptions.some((action) => action.ref === bulkActionRef)
                    ? [{ value: bulkActionRef, label: bulkActionRef }]
                    : []),
                ]}
                placeholder="Select a bulk action (optional)"
              />
              <p className="mt-1 text-xs text-gray-500">
                Starts when the pending backlog reaches the bulk threshold.
              </p>
            </div>
            {bulkActionRef && (
              <div>
                <label
                  htmlFor="bulk-dispatch-threshold"
                  className="block text-sm font-medium text-gray-700 mb-1"
                >
                  Bulk dispatch threshold
                </label>
                <input
                  id="bulk-dispatch-threshold"
                  type="number"
                  min={1}
                  max={bulkDelivery === "api" ? 4294967295 : 256}
                  value={bulkThreshold}
                  onChange={(event) => setBulkThreshold(event.target.value)}
                  className="w-full rounded-lg border border-gray-300 px-3 py-2 text-sm"
                />
              </div>
            )}
          </div>

          {bulkActionRef && (
            <div className="space-y-3">
              <div>
                <label
                  htmlFor="bulk-delivery"
                  className="block text-sm font-medium text-gray-700 mb-1"
                >
                  Bulk item delivery
                </label>
                <select
                  id="bulk-delivery"
                  value={bulkDelivery}
                  onChange={(event) =>
                    setBulkDelivery(
                      event.target.value === "api" ? "api" : "inline",
                    )
                  }
                  className="w-full rounded-lg border border-gray-300 px-3 py-2 text-sm"
                >
                  <option value="inline">Action input and result</option>
                  <option value="api">Queue items API</option>
                </select>
              </div>
              {bulkDelivery === "api" && (
                <div className="space-y-3">
                  <div>
                    <label
                      htmlFor="bulk-run-size"
                      className="block text-sm font-medium text-gray-700 mb-1"
                    >
                      Items per bulk run
                    </label>
                    <input
                      id="bulk-run-size"
                      type="number"
                      min={1}
                      max={QUEUE_EXECUTION_ITEM_LIMIT}
                      value={bulkRunSize}
                      onChange={(event) => setBulkRunSize(event.target.value)}
                      placeholder="Require the whole backlog"
                      className="w-full rounded-lg border border-gray-300 px-3 py-2 text-sm"
                    />
                    <p className="mt-1 text-xs text-gray-500">
                      Set a limit to drain a large backlog in successive bulk
                      runs.
                    </p>
                  </div>
                  <div className="rounded-lg border border-gray-200 p-3 text-sm text-gray-700">
                    <p>Bulk action permission sets</p>
                    <p className="mt-1 font-mono">
                      {bulkPermissionRefs.length
                        ? bulkPermissionRefs.join(", ")
                        : "None selected"}
                    </p>
                    <p className="mt-1 text-xs text-gray-500">
                      {permissionSetRefs === null
                        ? "Inherited from the bulk action."
                        : "The queue override applies to both dispatch actions."}
                    </p>
                    <button
                      type="button"
                      onClick={checkBulkPermissions}
                      disabled={!fullRef || checkingBulkPermissions}
                      className="mt-2 text-blue-700 hover:underline disabled:opacity-50"
                    >
                      {checkingBulkPermissions
                        ? "Checking permissions…"
                        : "Check bulk permissions"}
                    </button>
                    {currentBulkPermissionCheck && (
                      <p
                        role={
                          currentBulkPermissionCheck.ok ? "status" : "alert"
                        }
                        className={
                          currentBulkPermissionCheck.ok
                            ? "mt-2 text-green-700"
                            : "mt-2 text-red-700"
                        }
                      >
                        {currentBulkPermissionCheck.message}
                      </p>
                    )}
                  </div>
                </div>
              )}
              <label className="flex items-start gap-2 text-sm font-medium text-gray-700">
                <input
                  type="checkbox"
                  checked={bulkActionParams !== null}
                  onChange={(event) => {
                    setBulkActionParams(event.target.checked ? {} : null);
                    setBulkActionParamFieldErrors({});
                  }}
                />
                Customize bulk action parameters
              </label>
              {bulkActionParams !== null &&
                (isFetchingBulkAction && !bulkActionData ? (
                  <p role="status" className="text-sm text-gray-600">
                    Loading bulk action parameters...
                  </p>
                ) : (
                  <>
                    {bulkDelivery === "inline" && (
                      <p className="text-xs text-gray-500">
                        Use <code>{"{{ items }}"}</code> for the pending
                        payloads and <code>{"{{ queue_items }}"}</code> for
                        records with queue item IDs.
                      </p>
                    )}
                    <ParamSchemaForm
                      key={bulkActionRef}
                      schema={bulkActionParamSchema}
                      values={bulkActionParams}
                      onChange={(values) => {
                        setBulkActionParams(values);
                        setBulkActionParamFieldErrors({});
                      }}
                      errors={bulkActionParamFieldErrors}
                      allowTemplates
                      templateExpression={
                        bulkDelivery === "api"
                          ? "{{ queue.ref }}"
                          : "{{ items }}"
                      }
                    />
                  </>
                ))}
              {errors.bulk_action_params && (
                <p role="alert" className="text-sm text-red-600">
                  {errors.bulk_action_params}
                </p>
              )}
            </div>
          )}

          <div>
            <label className="block text-sm font-medium text-gray-700 mb-1">
              Trace tag template
            </label>
            <input
              value={traceTagTemplate}
              onChange={(e) => setTraceTagTemplate(e.target.value)}
              className="w-full rounded-lg border border-gray-300 px-3 py-2 text-sm"
              placeholder="e.g., {{ queue.ref }}.{{ queue.dispatch_id }}"
            />
            <p className="mt-1 text-xs text-gray-500">
              Optional. Leave blank to use defaults:
              <span className="ml-1 font-mono">
                &lt;queue_ref&gt;.&lt;work_item_id&gt;
              </span>{" "}
              for single dispatch and
              <span className="ml-1 font-mono">
                &lt;queue_ref&gt;.&lt;dispatch_id&gt;
              </span>{" "}
              for batch dispatch.
            </p>
          </div>

          <div>
            <h3 className="text-sm font-medium text-gray-700 mb-3">
              Action parameters
            </h3>
            {selectedDispatchAction &&
            isFetchingSelectedAction &&
            !selectedActionData ? (
              <div className="p-4 bg-gray-50 rounded-lg text-center text-sm text-gray-600">
                Loading action parameters...
              </div>
            ) : selectedDispatchAction ? (
              <ParamSchemaForm
                key={dispatchActionRef}
                schema={dispatchActionParamSchema}
                values={actionParams}
                onChange={(values) => {
                  setActionParams(values);
                  setActionParamFieldErrors({});
                }}
                errors={actionParamFieldErrors}
                allowTemplates
                hideTemplateHint
                templateNamespace="item"
              />
            ) : (
              <div className="p-4 bg-gray-50 rounded-lg text-center text-sm text-gray-600">
                Select a dispatch action to configure its parameters.
              </div>
            )}
            <p className="mt-1 text-xs text-gray-500">
              Use queue templates like{" "}
              <span className="font-mono">{"{{ item }}"}</span> for single
              dispatch,
              <span className="font-mono"> {"{{ items }}"} </span> for batch
              dispatch, and
              <span className="font-mono"> {"{{ queue }}"} </span> for queue
              metadata.
            </p>
            {errors.action_params && (
              <p className="mt-1 text-sm text-red-600">
                {errors.action_params}
              </p>
            )}
          </div>

          <div>
            <label
              htmlFor="batch-requester-grouping"
              className="block text-sm font-medium text-gray-700 mb-1"
            >
              Requester grouping
            </label>
            <select
              id="batch-requester-grouping"
              value={separateRequesters ? "separate" : "aggregate"}
              onChange={(event) =>
                setSeparateRequesters(event.target.value === "separate")
              }
              className="w-full rounded-lg border border-gray-300 px-3 py-2 text-sm"
            >
              <option value="aggregate">
                Aggregate across requesters, default
              </option>
              <option value="separate">Separate batches by requester</option>
            </select>
            <p className="mt-1 text-xs text-gray-500">
              Applies to batch dispatch. Grouping does not grant contributors
              access to the whole batch's results or logs.
            </p>
          </div>

          {errors.config && (
            <p className="text-sm text-red-600" role="alert">
              {errors.config}
            </p>
          )}

          <div className="rounded-lg border border-gray-200">
            <button
              type="button"
              onClick={() => setAdvancedConfigOpen((open) => !open)}
              className="flex w-full items-center justify-between gap-3 px-4 py-3 text-left"
              aria-expanded={advancedConfigOpen}
            >
              <span>
                <span className="block text-sm font-medium text-gray-900">
                  Advanced queue config
                </span>
                <span className="mt-1 block text-xs text-gray-500">
                  Configure dispatch tuning, update behavior, execution token
                  permissions, and queue ack contract.
                </span>
              </span>
              <span className="text-lg text-gray-500" aria-hidden="true">
                {advancedConfigOpen ? "-" : "+"}
              </span>
            </button>

            {advancedConfigOpen && (
              <div className="border-t border-gray-200 p-4 space-y-4">
                <div>
                  <label className="block text-sm font-medium text-gray-700 mb-1">
                    Default priority
                  </label>
                  <input
                    type="number"
                    value={defaultPriority}
                    onChange={(e) => setDefaultPriority(Number(e.target.value))}
                    className="w-full rounded-lg border border-gray-300 px-3 py-2 text-sm"
                  />
                </div>

                <label className="flex items-start gap-3 rounded-lg border border-gray-200 p-4">
                  <input
                    type="checkbox"
                    checked={effectiveAllowPendingUpdate}
                    onChange={(e) => setAllowPendingUpdate(e.target.checked)}
                    disabled={isImmutableStrategy}
                    className="mt-1 h-4 w-4 rounded border-gray-300 text-blue-600 focus:ring-blue-500"
                  />
                  <span>
                    <span className="block text-sm font-medium text-gray-900">
                      Allow pending item updates
                    </span>
                    <span className="block text-sm text-gray-500">
                      When enabled, enqueue requests can update an existing
                      queued or retry item with the same key.
                    </span>
                    {isImmutableStrategy && (
                      <span className="mt-2 block text-sm text-amber-700">
                        Immutable queues always reject duplicate pending keys,
                        so pending updates are turned off.
                      </span>
                    )}
                  </span>
                </label>

                <div>
                  <label className="block text-sm font-medium text-gray-700 mb-1">
                    Update strategy
                  </label>
                  <select
                    value={updateStrategy}
                    onChange={(e) =>
                      setUpdateStrategy(
                        e.target.value as WorkQueueUpdateStrategy,
                      )
                    }
                    className="w-full rounded-lg border border-gray-300 px-3 py-2 text-sm"
                  >
                    <option value={WorkQueueUpdateStrategy.REPLACE}>
                      Replace existing payload + metadata
                    </option>
                    <option value={WorkQueueUpdateStrategy.MERGE_PATCH}>
                      Merge patch existing payload + metadata
                    </option>
                    <option value={WorkQueueUpdateStrategy.IMMUTABLE}>
                      Reject duplicate pending item keys
                    </option>
                  </select>
                </div>

                <div>
                  <label className="block text-sm font-medium text-gray-700 mb-1">
                    Batch mode
                  </label>
                  <select
                    value={batchMode}
                    onChange={(e) =>
                      setBatchMode(e.target.value as WorkQueueBatchMode)
                    }
                    className="w-full rounded-lg border border-gray-300 px-3 py-2 text-sm"
                  >
                    <option value={WorkQueueBatchMode.SINGLE}>
                      Single item dispatch
                    </option>
                    <option value={WorkQueueBatchMode.BATCH}>
                      Batch dispatch
                    </option>
                  </select>
                </div>

                {batchMode === WorkQueueBatchMode.BATCH && (
                  <>
                    {renderTunableControls({
                      label: "Batch size",
                      description:
                        "Maximum number of queue items leased into one execution.",
                      source: batchSizeSource,
                      setSource: setBatchSizeSource,
                      value: batchSizeValue,
                      setValue: setBatchSizeValue,
                      path: batchSizePath,
                      setPath: setBatchSizePath,
                      keyRef: batchSizeKeyRef,
                      setKeyRef: setBatchSizeKeyRef,
                      fallback: batchSizeFallback,
                      setFallback: setBatchSizeFallback,
                    })}

                    <div className="rounded-lg border border-gray-200 p-4 space-y-4">
                      <div>
                        <h3 className="text-sm font-medium text-gray-900">
                          Batch coalescing
                        </h3>
                        <p className="mt-1 text-xs text-gray-500">
                          Start from the first queued batch item, then hoist
                          later items with the same grouping value.
                        </p>
                      </div>

                      <label className="flex items-start gap-3">
                        <input
                          type="checkbox"
                          checked={coalescingEnabled}
                          onChange={(e) =>
                            setCoalescingEnabled(e.target.checked)
                          }
                          className="mt-1 h-4 w-4 rounded border-gray-300 text-blue-600 focus:ring-blue-500"
                        />
                        <span>
                          <span className="block text-sm font-medium text-gray-900">
                            Enable coalescing
                          </span>
                          <span className="block text-sm text-gray-500">
                            Group batch items by a payload path.
                          </span>
                        </span>
                      </label>

                      <div>
                        <label className="block text-sm font-medium text-gray-700 mb-1">
                          Group by payload path
                        </label>
                        <input
                          value={coalescingGroupByPath}
                          disabled={!coalescingEnabled}
                          onChange={(e) =>
                            setCoalescingGroupByPath(e.target.value)
                          }
                          className="w-full rounded-lg border border-gray-300 px-3 py-2 text-sm disabled:bg-gray-100"
                          placeholder="attributes.sobject_type"
                        />
                        <p className="mt-1 text-xs text-gray-500">
                          Dot-separated payload path used to group batch items,
                          such as
                          <span className="font-mono">
                            {" "}
                            attributes.sobject_type
                          </span>
                          .
                        </p>
                      </div>

                      <label className="flex items-start gap-3">
                        <input
                          type="checkbox"
                          checked={coalescingAcrossPriorities}
                          disabled={!coalescingEnabled}
                          onChange={(e) =>
                            setCoalescingAcrossPriorities(e.target.checked)
                          }
                          className="mt-1 h-4 w-4 rounded border-gray-300 text-blue-600 focus:ring-blue-500 disabled:cursor-not-allowed"
                        />
                        <span>
                          <span className="block text-sm font-medium text-gray-900">
                            Coalesce batches across priorities
                          </span>
                          <span className="block text-sm text-gray-500">
                            When disabled, only items in the anchor item&apos;s
                            priority band may be hoisted into the batch.
                          </span>
                        </span>
                      </label>
                    </div>
                  </>
                )}

                {renderTunableControls({
                  label: "Concurrency",
                  description:
                    "Maximum number of queue executions that may run at the same time.",
                  source: concurrencySource,
                  setSource: setConcurrencySource,
                  value: concurrencyValue,
                  setValue: setConcurrencyValue,
                  path: concurrencyPath,
                  setPath: setConcurrencyPath,
                  keyRef: concurrencyKeyRef,
                  setKeyRef: setConcurrencyKeyRef,
                  fallback: concurrencyFallback,
                  setFallback: setConcurrencyFallback,
                })}

                <div>
                  <label className="block text-sm font-medium text-gray-700 mb-1">
                    Retry limit
                  </label>
                  <input
                    type="number"
                    min={0}
                    step={1}
                    value={retryLimit}
                    onChange={(e) => setRetryLimit(e.target.value)}
                    className="w-full rounded-lg border border-gray-300 px-3 py-2 text-sm"
                    placeholder="0"
                  />
                  <p className="mt-1 text-xs text-gray-500">
                    Number of times an item may return to{" "}
                    <span className="font-mono">Retry</span> before it is marked{" "}
                    <span className="font-mono">Failed</span>.
                  </p>
                  {errors.retry_limit && (
                    <p className="mt-1 text-sm text-red-600">
                      {errors.retry_limit}
                    </p>
                  )}
                </div>

                <div>
                  <label className="block text-sm font-medium text-gray-700 mb-1">
                    Sequential inter-execution delay (seconds)
                  </label>
                  <input
                    type="number"
                    min={0}
                    step={1}
                    value={interExecutionDelaySeconds}
                    onChange={(e) =>
                      setInterExecutionDelaySeconds(e.target.value)
                    }
                    className="w-full rounded-lg border border-gray-300 px-3 py-2 text-sm"
                    placeholder="0"
                  />
                  <p className="mt-1 text-xs text-gray-500">
                    Only applies when concurrency resolves to{" "}
                    <span className="font-mono">1</span>. The cooldown starts
                    after the prior queue execution reaches a terminal state.
                  </p>
                  {errors.inter_execution_delay_seconds && (
                    <p className="mt-1 text-sm text-red-600">
                      {errors.inter_execution_delay_seconds}
                    </p>
                  )}
                </div>

                <div className="rounded-lg border border-gray-200 p-4">
                  <label className="block text-sm font-medium text-gray-700 mb-1">
                    Execution API token permissions
                  </label>
                  <select
                    value={permissionMode}
                    onChange={(e) =>
                      setPermissionMode(
                        e.target.value as PermissionOverrideMode,
                      )
                    }
                    className="w-full rounded-lg border border-gray-300 px-3 py-2 text-sm"
                  >
                    <option value="inherit">
                      Inherit dispatch action default
                    </option>
                    <option value="none">No execution API token</option>
                    <option value="custom">Custom permission set refs</option>
                  </select>
                  {permissionMode === "custom" && (
                    <input
                      value={permissionSetRefsInput}
                      onChange={(e) =>
                        setPermissionSetRefsInput(e.target.value)
                      }
                      className="mt-3 w-full rounded-lg border border-gray-300 px-3 py-2 text-sm"
                      placeholder="standard, core.queue_worker"
                    />
                  )}
                  <p className="mt-2 text-xs text-gray-500">
                    Applies to executions dispatched from this queue. Custom
                    refs are comma-separated; use{" "}
                    <span className="font-mono">standard</span> for
                    action/pack-scoped keys and artifacts.
                  </p>
                </div>

                <div>
                  <label className="block text-sm font-medium text-gray-700 mb-1">
                    Ack contract version
                  </label>
                  <input
                    type="number"
                    min={1}
                    step={1}
                    value={ackContractVersion}
                    onChange={(e) => setAckContractVersion(e.target.value)}
                    className="w-full rounded-lg border border-gray-300 px-3 py-2 text-sm"
                  />
                  <p className="mt-1 text-xs text-gray-500">
                    Version of the <span className="font-mono">queue_ack</span>{" "}
                    result shape expected from the dispatch action.
                  </p>
                </div>
              </div>
            )}
          </div>
        </div>
      </div>

      <div className="flex items-center justify-end gap-3">
        <button
          type="button"
          onClick={() =>
            navigate(
              isEditing && initialData
                ? `/queues/${encodeURIComponent(initialData.ref)}`
                : "/queues",
            )
          }
          className="px-4 py-2 rounded-lg bg-gray-100 text-gray-700 hover:bg-gray-200 transition-colors"
        >
          Cancel
        </button>
        <button
          type="submit"
          disabled={isSubmitting}
          className="px-4 py-2 rounded-lg bg-blue-600 text-white hover:bg-blue-700 transition-colors disabled:opacity-50 disabled:cursor-not-allowed"
        >
          {isSubmitting
            ? "Saving..."
            : isEditing
              ? "Save Changes"
              : "Create Queue"}
        </button>
      </div>
    </form>
  );
}
