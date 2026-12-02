import { useRef, useState, type FormEvent } from "react";
import { Link } from "react-router-dom";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { Check, LockKeyhole, Play } from "lucide-react";
import { ApiError, DashboardsService } from "@/api";
import { ContractFieldForm } from "@/components/common/ContractValueForm";
import { DashboardLauncherDialog } from "@/components/dashboard/DashboardLauncherDialog";
import {
  launcherFields,
  useDashboardLauncherSchema,
} from "@/hooks/useDashboardLauncherSchema";
import { formatJsonValue } from "@/lib/format-utils";
import { toJsonValue } from "@/lib/json-value";
import type {
  DashboardLauncherCardSpec,
  DashboardLauncherInput,
} from "@/types/dashboard";

export type DashboardLauncherTarget = {
  dashboardRef: string;
  dashboardId: number;
  revision: number;
  canExecute: boolean;
};

const executeClass =
  "inline-flex items-center justify-center gap-2 rounded-md bg-blue-600 px-3 py-2 text-sm font-medium text-white hover:bg-blue-700 disabled:cursor-not-allowed disabled:opacity-50";

export function DashboardActionLauncher({
  card,
  target,
}: {
  card: DashboardLauncherCardSpec;
  target?: DashboardLauncherTarget;
}) {
  const { launcher } = card;
  const queryClient = useQueryClient();
  const schema = useDashboardLauncherSchema(launcher.action_ref);
  const [overrides, setOverrides] = useState<Record<string, unknown>>({});
  const [dialog, setDialog] = useState<"inputs" | "confirm" | null>(null);
  const [missing, setMissing] = useState<string[]>([]);
  const submitting = useRef(false);
  const mutation = useMutation({
    mutationFn: (launchTarget: DashboardLauncherTarget) =>
      DashboardsService.executeDashboardLauncher({
        ref: launchTarget.dashboardRef,
        cardId: card.id,
        requestBody: {
          dashboard_id: launchTarget.dashboardId,
          expected_revision: launchTarget.revision,
          parameters: Object.fromEntries(
            Object.entries(overrides).map(([name, value]) => [
              name,
              toJsonValue(value),
            ]),
          ),
        },
      }),
    onSuccess: () => {
      setOverrides({});
      setMissing([]);
      setDialog(null);
    },
    onSettled: () => {
      submitting.current = false;
      void queryClient.invalidateQueries({ queryKey: ["executions"] });
    },
  });

  const fields = schema.data ? launcherFields(schema.data) : [];
  const availableFields = fields.flatMap((field) => {
    if (!Object.hasOwn(launcher.inputs, field.name)) return [];
    const binding = launcher.inputs[field.name];
    return [{ ...field, binding }];
  });
  const invalidConfiguration =
    Boolean(schema.data) &&
    (availableFields.length !== Object.keys(launcher.inputs).length ||
      availableFields.some(
        ({ secret, binding }) => secret && binding.value !== undefined,
      ));
  const disabled =
    !target?.canExecute ||
    !schema.data ||
    invalidConfiguration ||
    mutation.isPending;
  const primary = availableFields.filter(
    ({ binding }) => binding.mode === "primary",
  );
  const advanced = availableFields.filter(
    ({ binding }) => binding.mode === "advanced",
  );
  const fixed = availableFields.filter(
    ({ binding }) => binding.mode === "fixed",
  );
  const inDialog = launcher.layout === "dialog";

  function restoreDefault(name: string) {
    setOverrides((current) =>
      Object.fromEntries(
        Object.entries(current).filter(([field]) => field !== name),
      ),
    );
  }
  function execute() {
    if (!target || disabled || submitting.current) return;
    submitting.current = true;
    mutation.mutate(target);
  }
  function submit(event: FormEvent) {
    event.preventDefault();
    if (disabled || submitting.current) return;
    if (mutation.error) mutation.reset();
    const missing = [...primary, ...advanced].filter(
      (field) =>
        field.required &&
        (Object.hasOwn(overrides, field.name)
          ? overrides[field.name] === undefined
          : field.binding.value === undefined &&
            field.defaultValue === undefined),
    );
    setMissing(missing.map(({ name }) => name));
    if (missing.length) return;
    if (launcher.confirm) setDialog("confirm");
    else execute();
  }

  function valueFor(field: {
    name: string;
    binding: DashboardLauncherInput;
    defaultValue: unknown;
    secret: boolean;
  }) {
    if (Object.hasOwn(overrides, field.name)) return overrides[field.name];
    if (field.secret) return undefined;
    return field.binding.value !== undefined
      ? field.binding.value
      : field.defaultValue;
  }

  const renderField = (
    field: (typeof availableFields)[number],
    compact: boolean,
  ) => (
    <div
      key={field.name}
      className={compact ? "space-y-1 text-xs" : "space-y-1.5 text-sm"}
    >
      <div className="flex flex-wrap items-baseline justify-between gap-x-2">
        <span className="font-medium text-gray-800">
          {field.label}
          {field.required ? " *" : ""}
        </span>
        {field.binding.value !== undefined && !field.secret && (
          <span className="break-all text-xs text-gray-500">
            Default · {formatJsonValue(field.binding.value)}
          </span>
        )}
      </div>
      <ContractFieldForm
        contract={schema.data?.contract}
        name={field.name}
        label={field.label}
        value={valueFor(field)}
        required={field.required}
        disabled={disabled}
        onChange={(value) => {
          if (value === undefined) restoreDefault(field.name);
          else setOverrides((current) => ({ ...current, [field.name]: value }));
          setMissing((current) =>
            current.filter((name) => name !== field.name),
          );
        }}
      />
      {missing.includes(field.name) && (
        <p role="alert" className="text-xs text-red-700">
          This field is required.
        </p>
      )}
      {Object.hasOwn(overrides, field.name) &&
        field.binding.value !== undefined && (
          <button
            type="button"
            className="text-xs font-medium text-blue-700 hover:underline"
            onClick={() => restoreDefault(field.name)}
            disabled={disabled}
            aria-label={`Restore default for ${field.label}`}
          >
            Restore default
          </button>
        )}
    </div>
  );

  const errors = mutation.error && (
    <p role="alert" className="text-sm text-red-700">
      {mutation.error instanceof ApiError && mutation.error.status < 500 ? (
        mutation.error.message
      ) : (
        <>
          Could not confirm the launch. Check{" "}
          <Link to="/executions" className="underline">
            execution history
          </Link>{" "}
          before trying again.
        </>
      )}
    </p>
  );
  const fieldsContent = (
    <>
      {primary.map((field) => renderField(field, false))}
      {advanced.length > 0 && (
        <details
          open={
            launcher.layout === "presets" ||
            advanced.some(({ name }) => missing.includes(name))
          }
          onInvalidCapture={(event) => {
            event.currentTarget.open = true;
          }}
          className="rounded-md border border-gray-200 bg-gray-50 text-xs text-gray-700"
        >
          <summary className="cursor-pointer px-2.5 py-2 font-medium">
            Advanced inputs ({advanced.length})
            {advanced.some(({ name }) => Object.hasOwn(overrides, name)) && (
              <span className="ml-2 font-normal text-blue-700">
                Edited for this run
              </span>
            )}
          </summary>
          <div className="space-y-2.5 px-2.5 pb-2.5">
            {advanced.map((field) => renderField(field, true))}
          </div>
        </details>
      )}
      {fixed.length > 0 && (
        <details className="text-xs text-gray-600">
          <summary className="w-fit cursor-pointer py-1 hover:text-gray-900">
            <span className="inline-flex items-center gap-1 align-middle">
              <LockKeyhole size={12} aria-hidden="true" /> Fixed inputs (
              {fixed.length})
            </span>
          </summary>
          <dl className="mt-1 space-y-1 rounded-md bg-gray-50 px-2.5 py-2">
            {fixed.map((field) => (
              <div
                key={field.name}
                className="flex flex-wrap justify-between gap-x-3"
              >
                <dt>{field.label}</dt>
                <dd className="break-all font-medium text-gray-900">
                  {field.secret
                    ? "Hidden"
                    : formatJsonValue(field.binding.value)}
                </dd>
              </div>
            ))}
          </dl>
        </details>
      )}
    </>
  );
  const executeButton = (
    <button type="submit" disabled={disabled} className={executeClass}>
      <Play size={15} /> {mutation.isPending ? "Starting…" : "Execute"}
    </button>
  );

  return (
    <article className="flex h-full min-w-0 flex-col rounded-lg border border-gray-200 bg-white p-4 shadow-sm">
      <header className="mb-3 flex shrink-0 items-start gap-3">
        <span className="flex h-9 w-9 shrink-0 items-center justify-center rounded-lg bg-blue-50 text-blue-700">
          <Play size={17} />
        </span>
        <div className="min-w-0">
          <h3 className="break-words text-sm font-semibold text-gray-900">
            {card.title}
          </h3>
          <p className="mt-0.5 break-all font-mono text-xs text-gray-500">
            {launcher.action_ref || "Choose an action"}
          </p>
          {card.subtitle && (
            <p className="mt-1 text-xs text-gray-600">{card.subtitle}</p>
          )}
        </div>
      </header>
      <form className="flex min-h-0 flex-1 flex-col" onSubmit={submit}>
        <div className="min-h-0 flex-1 space-y-2 overflow-auto">
          {schema.isLoading && (
            <p className="text-xs text-gray-500">Loading action inputs…</p>
          )}
          {schema.isError && (
            <p role="alert" className="text-xs text-red-700">
              Action inputs are unavailable.
            </p>
          )}
          {invalidConfiguration && (
            <p role="alert" className="text-xs text-red-700">
              Review this launcher in the dashboard editor. The action inputs
              have changed.
            </p>
          )}
          {!target && (
            <p className="text-xs text-gray-500">
              Launch actions from the published dashboard.
            </p>
          )}
          {target && !target.canExecute && (
            <p className="text-xs text-gray-500">
              Action execution permission is required.
            </p>
          )}
          {!inDialog && fieldsContent}
          {!dialog && errors}
        </div>
        <div className="mt-2 flex shrink-0 flex-wrap items-center justify-between gap-2">
          {inDialog ? (
            <button
              type="button"
              disabled={
                !schema.data || invalidConfiguration || mutation.isPending
              }
              className={executeClass}
              onClick={() => {
                if (mutation.error) mutation.reset();
                setDialog("inputs");
              }}
            >
              <Play size={15} />{" "}
              {!target?.canExecute
                ? "View inputs"
                : primary.length || advanced.length
                  ? "Configure & execute"
                  : "Review & execute"}
            </button>
          ) : (
            executeButton
          )}
          {mutation.data && (
            <span role="status">
              <Link
                to={`/executions/${mutation.data.data.id}`}
                className="inline-flex items-center gap-1 text-xs font-medium text-blue-700 hover:underline"
              >
                <Check size={14} aria-hidden="true" /> Execution #
                {mutation.data.data.id}
              </Link>
              {mutation.data.message && (
                <span className="block text-xs text-amber-800">
                  {mutation.data.message}
                </span>
              )}
            </span>
          )}
        </div>
      </form>
      {dialog === "inputs" && (
        <DashboardLauncherDialog
          key="inputs"
          title={card.title}
          onClose={() => {
            setOverrides({});
            setMissing([]);
            setDialog(null);
          }}
        >
          <form className="space-y-3" onSubmit={submit}>
            {fieldsContent}
            {errors}
            <div className="flex justify-end">{executeButton}</div>
          </form>
        </DashboardLauncherDialog>
      )}
      {dialog === "confirm" && (
        <DashboardLauncherDialog
          key="confirm"
          title={`Execute ${card.title}?`}
          onClose={() => setDialog(inDialog ? "inputs" : null)}
        >
          <p className="break-all font-mono text-xs text-gray-500">
            {launcher.action_ref}
          </p>
          <dl className="my-3 space-y-2 rounded-md bg-gray-50 p-3 text-sm">
            {availableFields.map((field) => {
              const value = valueFor(field);
              return (
                <div
                  key={field.name}
                  className="flex flex-wrap justify-between gap-x-3"
                >
                  <dt className="text-gray-600">{field.label}</dt>
                  <dd className="break-all font-medium">
                    {value === undefined
                      ? "Action default"
                      : field.secret
                        ? "Hidden"
                        : formatJsonValue(value)}
                  </dd>
                </div>
              );
            })}
          </dl>
          {errors}
          <div className="mt-4 flex justify-end gap-2">
            <button
              type="button"
              disabled={mutation.isPending}
              onClick={() => setDialog(inDialog ? "inputs" : null)}
              className="rounded-md border border-gray-300 px-3 py-2 text-sm text-gray-700"
            >
              {inDialog ? "Back" : "Cancel"}
            </button>
            <button
              type="button"
              disabled={disabled}
              className={executeClass}
              onClick={execute}
            >
              {mutation.isPending ? "Starting…" : "Execute"}
            </button>
          </div>
        </DashboardLauncherDialog>
      )}
    </article>
  );
}
