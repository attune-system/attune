import { startTransition, useCallback, useMemo, useOptimistic } from "react";
import { useLocation, useNavigate } from "react-router-dom";

type SearchParamUpdates = Record<
  string,
  string | number | string[] | undefined
>;

const MAX_U32 = 4_294_967_295;

export function useListSearchParams() {
  const { search, hash, state } = useLocation();
  const navigate = useNavigate();
  const [optimisticSearch, setOptimisticSearch] = useOptimistic(search);
  const searchParams = useMemo(
    () => new URLSearchParams(optimisticSearch),
    [optimisticSearch],
  );

  const updateSearchParams = useCallback(
    (updates: SearchParamUpdates, { replace = false } = {}) => {
      const next = new URLSearchParams(searchParams);
      for (const [key, value] of Object.entries(updates)) {
        if (Array.isArray(value)) {
          next.delete(key);
          for (const item of value) next.append(key, item);
        } else if (value === undefined || value === "") {
          next.delete(key);
        } else {
          next.set(key, String(value));
        }
      }
      const nextSearch = next.toString();
      if (nextSearch !== searchParams.toString()) {
        startTransition(() => {
          // Controlled inputs need the new value before the router commits.
          setOptimisticSearch(nextSearch);
          void navigate(
            { search: nextSearch, hash },
            { replace, state, preventScrollReset: true },
          );
        });
      }
    },
    [navigate, searchParams, hash, state, setOptimisticSearch],
  );

  const getPage = (pageSize: number) => {
    const page = positiveIntegerParam(searchParams.get("page")) ?? 1;
    // The API uses unsigned 32-bit page numbers and offsets.
    return page <= MAX_U32 && (page - 1) * pageSize <= MAX_U32 ? page : 1;
  };
  const setPage = useCallback(
    (nextPage: number) =>
      updateSearchParams({ page: nextPage === 1 ? undefined : nextPage }),
    [updateSearchParams],
  );

  return { searchParams, updateSearchParams, getPage, setPage };
}

export function positiveIntegerParam(value: string | null): number | undefined {
  if (!value || !/^\d+$/.test(value)) return undefined;
  const parsed = Number(value);
  return Number.isSafeInteger(parsed) && parsed > 0 ? parsed : undefined;
}

export function searchParamChoice<T extends string>(
  value: string | null,
  options: readonly T[],
): T | undefined {
  return options.find((option) => option === value);
}
