import { useDeferredValue, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { ActionsService } from "@/api";
import AutocompleteInput from "@/components/common/AutocompleteInput";
import { ContractFieldForm } from "@/components/common/ContractValueForm";
import { DashboardLauncherDialog } from "@/components/dashboard/DashboardLauncherDialog";
import {
  dashboardLauncherLayouts,
  launcherFields,
  useDashboardLauncherSchema,
} from "@/hooks/useDashboardLauncherSchema";
import type {
  DashboardLauncherCardSpec,
  DashboardLauncherInput,
  DashboardLauncherInputMode,
  DashboardLauncherLayout,
} from "@/types/dashboard";

const fieldClass =
  "w-full rounded-md border border-gray-300 bg-white px-2.5 py-2 text-sm";
const fieldLabel = "block space-y-1 text-sm font-medium text-gray-700";

export function DashboardLauncherEditor({
  card,
  onApply,
  onClose,
  onRemove,
}: {
  card: DashboardLauncherCardSpec;
  onApply: (card: DashboardLauncherCardSpec) => void;
  onClose: () => void;
  onRemove: () => void;
}) {
  const [draft, setDraft] = useState(card);
  const [actionRef, setActionRef] = useState(card.launcher.action_ref);
  const query = useDeferredValue(actionRef.trim());
  const actions = useQuery({
    queryKey: ["dashboard-launcher-action-search", query],
    queryFn: () =>
      ActionsService.searchActions({ q: query || undefined, pageSize: 20 }),
    staleTime: 30_000,
  });
  const schema = useDashboardLauncherSchema(draft.launcher.action_ref);
  const fields = schema.data ? launcherFields(schema.data) : [];
  const inputs = draft.launcher.inputs;

  function bindingFor(
    field: (typeof fields)[number],
  ): DashboardLauncherInput | undefined {
    if (Object.hasOwn(inputs, field.name)) {
      const binding = inputs[field.name];
      if (!field.secret) return binding;
      return { mode: "primary" };
    }
    return field.required && field.defaultValue === undefined
      ? { mode: "primary" }
      : undefined;
  }

  function setBinding(
    name: string,
    binding: DashboardLauncherInput | undefined,
  ) {
    const entries = Object.entries(inputs).filter(([key]) => key !== name);
    if (binding) entries.push([name, binding]);
    setDraft({
      ...draft,
      launcher: { ...draft.launcher, inputs: Object.fromEntries(entries) },
    });
  }

  const outOfDate =
    Object.keys(inputs).some(
      (name) => !fields.some((field) => field.name === name),
    ) ||
    fields.some(
      (field) =>
        field.secret &&
        Object.hasOwn(inputs, field.name) &&
        inputs[field.name].value !== undefined,
    );
  const selected = actionRef.trim() === draft.launcher.action_ref;
  const incomplete = fields.some((field) => {
    const binding = bindingFor(field);
    return binding && binding.mode !== "primary" && binding.value === undefined;
  });
  const canApply = Boolean(
    schema.data && selected && draft.title.trim() && !incomplete,
  );
  return (
    <DashboardLauncherDialog
      title="Configure action launcher"
      onClose={onClose}
    >
      <form
        className="space-y-4"
        onSubmit={(event) => {
          event.preventDefault();
          if (!canApply) return;
          onApply({
            ...draft,
            title: draft.title.trim(),
            launcher: {
              ...draft.launcher,
              inputs: Object.fromEntries(
                fields.flatMap((field) => {
                  const binding = bindingFor(field);
                  return binding ? [[field.name, binding]] : [];
                }),
              ),
            },
          });
        }}
      >
        <div className="grid items-end gap-2 sm:grid-cols-[minmax(0,1fr)_auto]">
          <AutocompleteInput
            label="Action reference"
            value={actionRef}
            onChange={setActionRef}
            suggestions={actions.data?.items.map(({ ref }) => ref) ?? []}
            placeholder="Search actions or enter a reference"
          />
          <button
            type="button"
            disabled={selected || !actionRef.trim()}
            className="rounded-md border border-gray-300 px-3 py-2 text-sm disabled:opacity-50"
            onClick={() =>
              setDraft({
                ...draft,
                launcher: {
                  ...draft.launcher,
                  action_ref: actionRef.trim(),
                  inputs: {},
                },
              })
            }
          >
            Use action
          </button>
        </div>
        <div className="grid gap-3 sm:grid-cols-2">
          <label className={fieldLabel}>
            <span>Title</span>
            <input
              required
              className={fieldClass}
              value={draft.title}
              onChange={(event) =>
                setDraft({ ...draft, title: event.target.value })
              }
            />
          </label>
          <label className={fieldLabel}>
            <span>Subtitle</span>
            <input
              className={fieldClass}
              value={draft.subtitle ?? ""}
              onChange={(event) =>
                setDraft({ ...draft, subtitle: event.target.value })
              }
            />
          </label>
        </div>
        <label className={fieldLabel}>
          <span>Launch layout</span>
          <select
            className={fieldClass}
            value={draft.launcher.layout}
            onChange={(event) =>
              setDraft({
                ...draft,
                launcher: {
                  ...draft.launcher,
                  layout: event.target.value as DashboardLauncherLayout,
                },
              })
            }
          >
            {Object.entries(dashboardLauncherLayouts).map(([id, label]) => (
              <option key={id} value={id}>
                {label}
              </option>
            ))}
          </select>
        </label>
        {draft.launcher.layout === "presets" && (
          <p className="text-xs text-gray-600">
            Advanced inputs start expanded on the card.
          </p>
        )}
        <label className="flex items-center gap-2 text-sm text-gray-700">
          <input
            type="checkbox"
            checked={draft.launcher.confirm ?? false}
            onChange={(event) =>
              setDraft({
                ...draft,
                launcher: { ...draft.launcher, confirm: event.target.checked },
              })
            }
          />
          Require confirmation
        </label>
        {schema.isLoading && (
          <p className="text-sm text-gray-500">Loading action inputs…</p>
        )}
        {schema.isError && (
          <p role="alert" className="text-sm text-red-700">
            Action inputs are unavailable. Check the action reference.
          </p>
        )}
        {schema.data && (
          <fieldset className="space-y-2">
            <legend className="mb-2 text-sm font-semibold">
              Action inputs
            </legend>
            <p className="text-xs text-gray-600">
              Primary fields are ready to edit. Advanced fields have editable
              defaults. Fixed values are read-only at launch.
            </p>
            {outOfDate && (
              <p role="status" className="text-xs text-amber-800">
                Applying will clear saved values for removed or secret inputs.
              </p>
            )}
            {fields.length === 0 && (
              <p className="text-sm text-gray-600">
                This action takes no parameters.
              </p>
            )}
            {fields.map((field) => {
              const binding = bindingFor(field);
              const requiresInput =
                field.required && field.defaultValue === undefined;
              return (
                <div
                  key={field.name}
                  className="space-y-2 rounded-md border border-gray-200 bg-gray-50 p-2.5"
                >
                  <label className="flex flex-wrap items-center justify-between gap-2 text-sm font-medium">
                    <span>{field.label}</span>
                    <select
                      className={`${fieldClass} !w-auto`}
                      value={binding?.mode ?? "omit"}
                      onChange={(event) => {
                        const mode = event.target.value as
                          DashboardLauncherInputMode | "omit";
                        setBinding(
                          field.name,
                          mode === "omit"
                            ? undefined
                            : {
                                mode,
                                value:
                                  mode === "primary"
                                    ? binding?.value
                                    : binding?.value !== undefined
                                      ? binding.value
                                      : field.initialValue,
                              },
                        );
                      }}
                    >
                      {!requiresInput && (
                        <option value="omit">Use action defaults</option>
                      )}
                      <option value="primary">Primary (editable)</option>
                      {!field.secret && (
                        <option value="advanced">Advanced (editable)</option>
                      )}
                      {!field.secret && (
                        <option value="fixed">Fixed (locked)</option>
                      )}
                    </select>
                  </label>
                  {field.secret && (
                    <p className="text-xs text-gray-600">
                      Enter secret values at launch.
                    </p>
                  )}
                  {binding?.mode === "primary" && !field.secret && (
                    <label className="flex items-center gap-2 text-xs text-gray-600">
                      <input
                        type="checkbox"
                        checked={binding.value !== undefined}
                        onChange={(event) =>
                          setBinding(field.name, {
                            mode: "primary",
                            value: event.target.checked
                              ? field.initialValue
                              : undefined,
                          })
                        }
                      />
                      Pre-fill a default
                    </label>
                  )}
                  {binding &&
                    (binding.mode !== "primary" ||
                      binding.value !== undefined) && (
                      <>
                        <p className="text-xs font-medium text-gray-700">
                          {binding.mode === "fixed"
                            ? "Fixed value"
                            : "Default value"}
                        </p>
                        <ContractFieldForm
                          contract={schema.data?.contract}
                          name={field.name}
                          label={`${field.label} ${binding.mode === "fixed" ? "fixed" : "default"} value`}
                          value={binding.value}
                          required
                          onChange={(value) =>
                            setBinding(field.name, { ...binding, value })
                          }
                        />
                      </>
                    )}
                </div>
              );
            })}
          </fieldset>
        )}
        {incomplete && (
          <p role="status" className="text-sm text-amber-800">
            Enter a saved value for each advanced and fixed input.
          </p>
        )}
        <div className="flex flex-wrap items-center justify-between gap-2 border-t border-gray-200 pt-3">
          <button
            type="button"
            onClick={onRemove}
            className="px-2 py-2 text-sm font-medium text-red-700 hover:underline"
          >
            Remove card
          </button>
          <div className="flex gap-2">
            <button
              type="button"
              onClick={onClose}
              className="rounded-md border border-gray-300 px-3 py-2 text-sm"
            >
              Cancel
            </button>
            <button
              type="submit"
              disabled={!canApply}
              className="rounded-md bg-blue-600 px-3 py-2 text-sm font-medium text-white hover:bg-blue-700 disabled:opacity-50"
            >
              Apply to dashboard
            </button>
          </div>
        </div>
      </form>
    </DashboardLauncherDialog>
  );
}
