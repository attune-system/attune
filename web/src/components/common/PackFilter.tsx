import { useMemo } from "react";
import { usePacks } from "@/hooks/usePacks";
import SearchableSelect from "@/components/common/SearchableSelect";

interface PackFilterProps {
  className?: string;
  label?: string;
  value: string;
  onChange: (pack: string) => void;
}

export default function PackFilter({
  className,
  label,
  value: selectedPack,
  onChange,
}: PackFilterProps) {
  const { data: packsData, isLoading } = usePacks({ pageSize: 1000 });
  const options = useMemo(() => {
    const packRefs = (packsData?.items ?? []).map((pack) => pack.ref);

    if (selectedPack && !packRefs.includes(selectedPack)) {
      packRefs.push(selectedPack);
    }

    return packRefs
      .sort((left, right) => left.localeCompare(right))
      .map((ref) => ({ value: ref, label: ref }));
  }, [packsData?.items, selectedPack]);

  return (
    <div className={className}>
      {label && (
        <label className="mb-1 block text-sm font-medium text-gray-700">
          {label}
        </label>
      )}
      <SearchableSelect
        id="pack-filter"
        ariaLabel="Filter by pack"
        options={options}
        value={selectedPack}
        onChange={(value) => onChange(String(value).trim())}
        placeholder={isLoading ? "Loading packs..." : "All packs"}
        disabled={isLoading && !selectedPack}
      />
    </div>
  );
}
