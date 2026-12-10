import { useState } from "react";

export function useFilterDraft<T extends Record<string, string | boolean>>(
  applied: T,
) {
  const key = JSON.stringify(applied);
  const [state, setState] = useState({ key, draft: applied });
  if (state.key !== key) {
    setState({ key, draft: applied });
  }

  return [
    state.key === key ? state.draft : applied,
    (draft: T) => setState({ key, draft }),
  ] as const;
}
