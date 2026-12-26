import { trackColumnName, TRACKS_DEFAULT_SORT } from "./trackColumns.ts";
import {
  playlistSyncKey,
  type IPlaylist,
  type SortModelItem,
  type PlaylistService,
  type PlaylistSyncStatus,
} from "./Types.tsx";

const services: PlaylistService[] = ["spotify", "youtube"];

/** The error of a playlist's export to a service, if its last sync failed:
    the live one from this session, else the saved one unless a sync has since
    started or succeeded. An export that is turned off has none. */
export function exportError(
  p: IPlaylist,
  service: PlaylistService,
  live: PlaylistSyncStatus | undefined,
): string | null {
  if (!p[service]) return null;
  if (live?.state === "failed") return live.error || "Sync failed";
  if (live?.state === "running" || live?.state === "synced") return null;
  return p[`${service}_status`]?.error ?? null;
}

/** Whether any of a playlist's exports failed its last sync. */
export const hasExportError = (
  p: IPlaylist,
  syncStatus: Record<string, PlaylistSyncStatus>,
) =>
  services.some(
    (s) => exportError(p, s, syncStatus[playlistSyncKey(p.id, s)]) !== null,
  );

type Condition = {
  filterType: string;
  type: string;
  filter?: string | number;
  filterTo?: number;
  dateFrom?: string;
  dateTo?: string;
};

const textOperators: Record<string, string> = {
  contains: "contains",
  notContains: "doesn’t contain",
  startsWith: "starts with",
  endsWith: "ends with",
  equals: "is",
  notEqual: "isn’t",
};
const comparisons: Record<string, string> = {
  equals: "=",
  notEqual: "≠",
  greaterThan: ">",
  greaterThanOrEqual: "≥",
  lessThan: "<",
  lessThanOrEqual: "≤",
};
const dateOperators: Record<string, string> = {
  equals: "on",
  notEqual: "on any date except",
  greaterThan: "after",
  greaterThanOrEqual: "on or after",
  lessThan: "before",
  lessThanOrEqual: "on or before",
};

function describeCondition(
  field: string,
  condition: Condition,
  useReleased: boolean,
): [subject: string, predicate: string] {
  const name = trackColumnName(field);
  const unsupported: [string, string] = [name, "(unsupported filter)"];
  if (!condition || typeof condition.type !== "string") return unsupported;
  const { type, filterType, filter, filterTo } = condition;
  if (type === "blank") return [name, "is blank"];
  if (type === "notBlank") return [name, "is not blank"];

  if (
    filterType === "text" &&
    typeof filter === "string" &&
    Object.hasOwn(textOperators, type)
  )
    return [name, `${textOperators[type]} “${filter}”`];
  if (filterType === "date" && typeof condition.dateFrom === "string") {
    const datePhrase = (value: string): [string, string] =>
      useReleased ? ["Released", value] : [name, `is ${value}`];
    const from = condition.dateFrom.slice(0, 10);
    if (type === "inRange" && typeof condition.dateTo === "string")
      return datePhrase(`${from} through ${condition.dateTo.slice(0, 10)}`);
    if (Object.hasOwn(dateOperators, type))
      return datePhrase(`${dateOperators[type]} ${from}`);
  }
  if (
    filterType === "number" &&
    typeof filter === "number" &&
    ((type === "inRange" && typeof filterTo === "number") ||
      Object.hasOwn(comparisons, type))
  ) {
    const value =
      type === "inRange"
        ? `${filter}–${filterTo}`
        : `${comparisons[type]} ${filter}`;
    if (field === "rating" || field === "bpm") {
      // Ratings are stored as integers. Keep fractional thresholds explicit.
      if (field === "rating" && Number.isInteger(filter)) {
        if (type === "greaterThan") return ["", `${filter + 1}+ stars`];
        if (type === "greaterThanOrEqual") return ["", `${filter}+ stars`];
      }
      const unit =
        field === "bpm"
          ? "BPM"
          : filter === 1 && type !== "inRange"
            ? "star"
            : "stars";
      return ["", `${type === "equals" ? filter : value} ${unit}`];
    }
    return [name, value];
  }
  return unsupported;
}

function describeFilter(field: string, model: unknown) {
  const filter = model as Condition & {
    operator?: string;
    conditions?: Condition[];
  };
  const conditions = Array.isArray(filter?.conditions)
    ? filter.conditions
    : [filter];
  const or =
    typeof filter?.operator === "string" &&
    filter.operator.toUpperCase() === "OR";
  // A blank date needs the noun “Release” for both conditions.
  const useReleased =
    field === "release_date" &&
    !conditions.some((c) => c?.type === "blank" || c?.type === "notBlank");
  let previousSubject = "";
  return conditions
    .map((condition) => {
      const [subject, predicate] = describeCondition(
        field,
        condition,
        useReleased,
      );
      const repeat = subject === previousSubject;
      previousSubject = subject;
      return subject && !repeat ? `${subject} ${predicate}` : predicate;
    })
    .join(or ? " or " : " and ");
}

function describeSort({ colId, sort }: SortModelItem) {
  const asc = sort === "asc";
  const name = trackColumnName(colId);
  if (colId === "release_date" || colId === "last_played")
    return `${name}, ${asc ? "oldest first" : "newest first"}`;
  if (["bpm", "rating", "play_count", "bp_id", "length"].includes(colId))
    return `${name}, ${asc ? "low to high" : "high to low"}`;
  return `${name}, ${asc ? "A to Z" : "Z to A"}`;
}

/** The toolbar omits the default view. Saved playlists always show the sort and any limit. */
export function describeView(
  {
    filter_model,
    sort_model,
    limit,
  }: Pick<IPlaylist, "filter_model" | "sort_model"> & { limit?: number | null },
  mode: "playlist" | "toolbar" = "playlist",
): string {
  const parts = Object.entries(filter_model)
    .map(([field, model]) => describeFilter(field, model))
    .filter(Boolean);
  if (mode === "playlist" && !parts.length) parts.push("all tracks");
  if (mode === "playlist" || !sameSort(sort_model, TRACKS_DEFAULT_SORT))
    parts.push(
      sort_model.length
        ? `by ${sort_model.map(describeSort).join(", then ")}`
        : "unsorted",
    );
  if (mode === "playlist" && limit != null) parts.push(`first ${limit}`);
  return parts.join(" · ");
}

const sameSort = (a: SortModelItem[], b: SortModelItem[]) =>
  a.length === b.length &&
  a.every(({ colId, sort }, i) => colId === b[i].colId && sort === b[i].sort);

/** A filter model with keys sorted and empty values dropped, for comparisons. */
const normalizeModel = (value: unknown): string =>
  JSON.stringify(value ?? {}, (_key, v: unknown) =>
    v && typeof v === "object" && !Array.isArray(v)
      ? Object.fromEntries(
          Object.entries(v)
            .filter(([, x]) => x !== null && x !== undefined)
            .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0)),
        )
      : v,
  );

type View = Pick<IPlaylist, "collection" | "filter_model" | "sort_model">;

/** Whether two views show the same: collection, filters and sorting. */
export const sameView = (a: View, b: View) =>
  a.collection === b.collection &&
  normalizeModel(a.filter_model) === normalizeModel(b.filter_model) &&
  sameSort(a.sort_model, b.sort_model);
