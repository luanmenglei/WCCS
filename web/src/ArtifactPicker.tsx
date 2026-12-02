import { useEffect, useState } from "react";
import { z } from "zod";
import { api } from "./api";

const catalog = z.object({
  more: z.boolean(),
  items: z.array(z.object({ id: z.string(), name: z.string() })),
});

export function ArtifactPicker({
  selected,
  multiple = false,
  onSelect,
  refresh = 0,
}: {
  selected: string[];
  multiple?: boolean;
  onSelect: (ids: string[]) => void;
  refresh?: number;
}) {
  const [search, setSearch] = useState("");
  const [page, setPage] = useState(0);
  const [result, setResult] = useState<z.infer<typeof catalog> | null>(null);
  const [error, setError] = useState("");
  const [names, setNames] = useState<Record<string, string>>({});
  useEffect(() => {
    let active = true;
    const timer = setTimeout(() => {
      void api(
        "distribution/catalog?" +
          new URLSearchParams({ search, page: String(page) }),
      )
        .then(catalog.parse)
        .then((value) => {
          if (active) {
            setResult(value);
            setError("");
            setNames((old) => ({
              ...old,
              ...Object.fromEntries(value.items.map((i) => [i.id, i.name])),
            }));
          }
        })
        .catch((e) => {
          if (active) {
            setError(String(e));
            setResult(null);
          }
        });
    }, 150);
    return () => {
      active = false;
      clearTimeout(timer);
    };
  }, [search, page, refresh]);
  return (
    <fieldset>
      <legend>选择已就绪资料</legend>
      <label>
        按文件名或版本搜索
        <input
          value={search}
          maxLength={128}
          onChange={(e) => {
            setSearch(e.target.value);
            setPage(0);
            setResult(null);
          }}
        />
      </label>
      {error && <p role="alert">{error}</p>}
      {result?.items.map((item) => (
        <label key={item.id}>
          <input
            type={multiple ? "checkbox" : "radio"}
            name={multiple ? undefined : "distribution-artifact"}
            checked={selected.includes(item.id)}
            onChange={(e) =>
              onSelect(
                multiple
                  ? e.target.checked
                    ? [...selected, item.id]
                    : selected.filter((id) => id !== item.id)
                  : [item.id],
              )
            }
          />
          {item.name} · {item.id.slice(0, 8)}
        </label>
      ))}
      {result && !result.items.length && <p>没有匹配的资料</p>}
      <button
        type="button"
        disabled={!page}
        onClick={() => {
          setPage(page - 1);
          setResult(null);
        }}
      >
        上一页
      </button>
      <button
        type="button"
        disabled={!result?.more}
        onClick={() => {
          setPage(page + 1);
          setResult(null);
        }}
      >
        下一页
      </button>
      <p>
        已选 {selected.length} 项{" "}
        {selected.map((id) => names[id] ?? id).join("、")}
      </p>
      {!!selected.length && (
        <button type="button" onClick={() => onSelect([])}>
          清除资料选择
        </button>
      )}
    </fieldset>
  );
}
