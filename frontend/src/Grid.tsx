import { trackHeaders, TRACKS_DEFAULT_SORT } from "./trackColumns.ts";
import type {
  ITrack,
  Action,
  RequestReply,
  ServerMsg,
  ClientMsg,
} from "./Types.tsx";

import {
  type CustomCellRendererProps,
  type CustomNoRowsOverlayProps,
} from "ag-grid-react";

import { IconButton } from "@astryxdesign/core/IconButton";
import { Tooltip } from "@astryxdesign/core/Tooltip";
import { Icon } from "@astryxdesign/core/Icon";
import Rating from "./Rating";
import { Button } from "@astryxdesign/core/Button";
import { Text } from "@astryxdesign/core/Text";
import { Divider } from "@astryxdesign/core/Divider";
import { Spinner } from "@astryxdesign/core/Spinner";
import { EmptyState } from "@astryxdesign/core/EmptyState";
import { StackItem, HStack } from "@astryxdesign/core/Stack";
import {
  DropdownMenu,
  DropdownMenuCheckboxItem,
  DropdownMenuItem,
} from "@astryxdesign/core/DropdownMenu";

import { AgGridReact } from "ag-grid-react";

import {
  type IDatasource,
  type RowClassParams,
  type ICellRendererParams,
  type IGetRowsParams,
  type ValueFormatterParams,
  type GetRowIdParams,
  type ColDef,
  type RowSelectionOptions,
  type SelectionColumnDef,
  type SelectionChangedEvent,
  type CellKeyDownEvent,
  type SuppressKeyboardEventParams,
  type FullWidthCellKeyDownEvent,
  themeQuartz,
  colorSchemeDark,
  type GridState,
  type StateUpdatedEvent,
  type ColumnResizedEvent,
  type GridSizeChangedEvent,
  type GridReadyEvent,
  type GridApi,
  type Column,
} from "ag-grid-community";

import { AllCommunityModule, ModuleRegistry } from "ag-grid-community";
import { useTheme } from "@astryxdesign/core/theme";
import { useMediaQuery } from "@astryxdesign/core/hooks";

import {
  useState,
  useMemo,
  useCallback,
  useEffect,
  useRef,
  type Dispatch,
  type RefObject,
} from "react";

import {
  PlayIcon,
  PlusIcon,
  HamburgerMenuIcon,
  Pencil1Icon,
  VideoIcon,
} from "@radix-ui/react-icons";

import { Columns3Cog } from "lucide-react";

import ChangeVideoDialog from "./ChangeVideoDialog.tsx";

import { EditTrackDialog } from "./EditDialog.tsx";
import { GridScrollButtons } from "./GridScrollButtons.tsx";
import { scrollGridToTop, useGridScrollState } from "./useGridScrollState.ts";
import { AudioCacheButton } from "./AudioCacheButton.tsx";
import SearchResultWarning from "./SearchResultWarning.tsx";
import logger from "./logger.tsx";
import { rowProgressStyle } from "./rowProgress.ts";
import ShazamIcon from "./ShazamIcon.tsx";
import SpotifyIcon from "./SpotifyIcon.tsx";
import YouTubeIcon from "./YouTubeIcon.tsx";

ModuleRegistry.registerModules([AllCommunityModule]);

// Not resizable, so a stateful `width` is safe here, and lets the compact layout change it.
const fixedWidth = (width: number): ColDef => ({
  width,
  minWidth: width,
  maxWidth: width,
  resizable: false,
  suppressAutoSize: true,
});

// Columns whose content has a typical length (e.g. "Extended Mix"): start at that width
// instead of growing to the longest value, but stay manually resizable. User-adjustable
// attributes are given as initial* ones throughout: a stateful `width`/`flex`/`hide` is
// re-applied whenever the column definitions change (e.g. crossing the compact
// breakpoint), discarding the user's resizing and column choices.
const compactWidth = (width: number): ColDef => ({
  initialWidth: width,
  minWidth: 60,
  suppressAutoSize: true,
});

// Free-text columns share whatever space the other columns leave, in proportion to their
// flex. They are resizable; resizing one takes space from the flex columns to its right.
// ag-Grid then gives the resized column (and may give flex columns to its left) a fixed
// width, so `keepFlexAfterResize` turns them back into flex columns once the drag ends:
// they keep the user's proportions and still fill the grid on a wider screen.
const flexWidth = (flex: number): ColDef => ({
  initialFlex: flex,
  minWidth: 120,
});

const isFlexColumn = (c: ColDef) => !!c.initialFlex;

// Per grid: the free-text columns' weights (their flex, or the width of one kept fixed) as
// last seen outside a drag, for a drag of another column that takes their flex away.
const flexWeights = new WeakMap<
  GridApi<ITrack>,
  { weights?: Map<string, number>; dragging: boolean; cramped?: boolean }
>();

const flexColumnsOf = (api: GridApi<ITrack>) =>
  api.getColumns()?.filter((c) => isFlexColumn(c.getColDef())) ?? [];

const currentWeights = (columns: Column[]) =>
  new Map(
    columns.map((c) => [c.getColId(), c.getFlex() ?? c.getActualWidth()]),
  );

// Whether the other columns leave the free-text ones less than their minimum widths: the
// grid scrolls sideways, and flex would hold every free-text column at its minimum.
const flexColumnsCramped = (api: GridApi<ITrack>, columns: Column[]) => {
  const { left, right } = api.getHorizontalPixelRange();
  const fixed = api
    .getAllDisplayedColumns()
    .filter((c) => !isFlexColumn(c.getColDef()))
    .reduce((sum, c) => sum + c.getActualWidth(), 0);
  const minimums = columns
    .filter((c) => c.isVisible())
    .reduce((sum, c) => sum + (c.getMinWidth() ?? 0), 0);
  return right - left - fixed < minimums;
};

const applyWeights = (
  api: GridApi<ITrack>,
  weights: Map<string, number>,
  only?: (colId: string) => boolean,
) => {
  const state = [...weights]
    .filter(([colId]) => !only || only(colId))
    .map(([colId, flex]) => ({ colId, flex }));
  // Applying only some (or none) leaves the rest fixed until `refitFlexColumns`.
  flexWeights.set(api, { weights, dragging: false, cramped: !!only });
  if (state.length) api.applyColumnState({ state });
};

// Only a finished drag is converted. Applying the state fires further (API-sourced) resize
// events, which just record the weights.
const keepFlexAfterResize = (ev: ColumnResizedEvent<ITrack>) => {
  const { api } = ev;
  const entry = flexWeights.get(api) ?? { dragging: false };
  const columns = flexColumnsOf(api);
  if (ev.source !== "uiColumnResized") {
    // Once every free-text column flexes again (e.g. the columns were reset), a cramped
    // drag's weights no longer apply.
    const allFlex = columns.every((c) => c.getFlex() != null);
    if (!entry.dragging && (!entry.cramped || allFlex)) {
      flexWeights.set(api, {
        dragging: false,
        weights: currentWeights(columns),
      });
    }
    return;
  }
  if (!ev.finished) {
    flexWeights.set(api, { ...entry, dragging: true });
    return;
  }
  const lostFlex = columns.filter((c) => c.getFlex() == null);
  if (!lostFlex.length) {
    flexWeights.set(api, { ...entry, dragging: false });
    return;
  }
  // The dragged column comes first, before any columns the drag reflowed.
  const dragged = ev.columns?.[0];
  if (!dragged || !isFlexColumn(dragged.getColDef())) {
    // Another column's drag took the free-text columns' flex: give them back their
    // weights, rather than widths that may only be their minimums.
    applyWeights(api, entry.weights ?? currentWeights(columns));
    return;
  }
  if (flexColumnsCramped(api, columns)) {
    // Flex would put the dragged column back at its minimum: keep its width, and the
    // others' flex, until the grid has room (`refitFlexColumns`). Its weight is its width,
    // with the others' flex on the same scale, as `restoreFlexColumns` reads the state
    // this leaves.
    const flexed = columns.filter((c) => c.getFlex() != null && c.isVisible());
    const flexTotal = flexed.reduce((sum, c) => sum + (c.getFlex() ?? 0), 0);
    const pxPerFlex = flexTotal
      ? flexed.reduce((sum, c) => sum + c.getActualWidth(), 0) / flexTotal
      : 1;
    const weights = new Map(
      columns.map((c) => {
        const flex = c.getFlex();
        return [
          c.getColId(),
          flex != null ? flex * pxPerFlex : c.getActualWidth(),
        ];
      }),
    );
    applyWeights(api, weights, () => false);
    return;
  }
  // A free-text column's drag sets their proportions to their widths now.
  applyWeights(
    api,
    new Map(columns.map((c) => [c.getColId(), c.getActualWidth()])),
  );
};

// Free-text columns kept at a fixed width in a cramped grid flex again, with the weights
// of the drag, once the columns fit.
const refitFlexColumns = ({ api }: GridSizeChangedEvent<ITrack>) => {
  const entry = flexWeights.get(api);
  if (!entry?.cramped || !entry.weights) return;
  const columns = flexColumnsOf(api);
  if (columns.every((c) => c.getFlex() != null)) {
    flexWeights.set(api, { dragging: false, weights: currentWeights(columns) });
    return;
  }
  const { left, right } = api.getHorizontalPixelRange();
  const used = api
    .getAllDisplayedColumns()
    .reduce((sum, c) => sum + c.getActualWidth(), 0);
  if (used <= right - left) applyWeights(api, entry.weights);
};

// Restoring a saved state clears the flex of every column its sizing doesn't list, so the
// free-text columns it lacks get their default flex back. Those then fill the grid, so the
// others keep any fixed width they were saved with. Otherwise a free-text column saved with
// a fixed width (resized before `keepFlexAfterResize`, or kept fixed in a cramped grid)
// keeps it for now, and `weights` gives it that width as its flex, the saved flex values
// put on the same scale by the pixels per flex unit their widths show. `seedFlexWeights`
// hands those to `refitFlexColumns`, which applies them once the columns fit (at once on
// a screen wider than the one they were saved on).
const restoreFlexColumns = (
  state: GridState,
  colDefs: ColDef[],
): { state: GridState; weights?: Map<string, number> } => {
  const saved = state.columnSizing?.columnSizingModel ?? [];
  const defaultFlex = new Map(
    colDefs.flatMap((c) =>
      c.field && c.initialFlex ? [[c.field, c.initialFlex] as const] : [],
    ),
  );
  const savedIds = new Set(saved.map((s) => s.colId));
  const missing = [...defaultFlex]
    .filter(([colId]) => !savedIds.has(colId))
    .map(([colId, flex]) => ({ colId, flex }));
  const flexSaved = saved.filter((s) => defaultFlex.has(s.colId));
  const fixed = flexSaved.some((s) => s.flex == null && s.width);
  if (missing.length || !fixed) {
    return {
      state: {
        ...state,
        columnSizing: { columnSizingModel: [...saved, ...missing] },
      },
    };
  }
  const sum = (xs: number[]) => xs.reduce((a, b) => a + b, 0);
  const flexed = flexSaved.filter((s) => s.flex && s.width);
  const flexTotal = sum(flexed.map((s) => s.flex ?? 0));
  const pxPerFlex = flexTotal
    ? sum(flexed.map((s) => s.width ?? 0)) / flexTotal
    : 1;
  const weights = new Map(
    flexSaved.flatMap((s) => {
      const weight = s.flex != null ? s.flex * pxPerFlex : s.width;
      return weight ? [[s.colId, weight] as const] : [];
    }),
  );
  const model = saved.map((s) =>
    s.flex != null && defaultFlex.has(s.colId)
      ? { ...s, flex: s.flex * pxPerFlex }
      : s,
  );
  return {
    state: { ...state, columnSizing: { columnSizingModel: model } },
    weights,
  };
};

const seedFlexWeights = (
  api: GridApi<ITrack>,
  weights: Map<string, number> | undefined,
) => {
  if (weights)
    flexWeights.set(api, { weights, dragging: false, cramped: true });
};

// The grid moves Tab from cell to cell, skipping the buttons within one. In the controls
// column, Tab and Shift+Tab step through the cell's buttons first, from the cell itself to the
// first, and leave the cell after the last (or before the first), as AG Grid suggests for
// custom cell components.
function tabWithinCell({ event }: SuppressKeyboardEventParams): boolean {
  if (event.key !== "Tab" || event.altKey || event.ctrlKey || event.metaKey)
    return false;
  const target = event.target as HTMLElement;
  const cell = target.closest(".ag-cell");
  if (!cell) return false;
  // A dialog rendered within the cell (the row's edit dialog) is left to the browser and its
  // focus trap: the grid would otherwise move Tab out of it to the next cell.
  const dialog = target.closest("dialog");
  if (dialog && cell.contains(dialog)) return true;
  const buttons = Array.from(
    cell.querySelectorAll<HTMLElement>("button, a[href]"),
  ).filter(
    (el) =>
      el.tabIndex >= 0 &&
      el.getClientRects().length > 0 &&
      !el.closest("dialog"),
  );
  const at = buttons.indexOf(target);
  const next = event.shiftKey ? (at < 0 ? -1 : at - 1) : at + 1;
  if (next < 0 || next >= buttons.length) return false;
  if (event.type === "keydown") {
    event.preventDefault();
    buttons[next].focus();
  }
  return true;
}

const controlsColumn = (width: number): ColDef => ({
  ...fixedWidth(width),
  suppressKeyboardEvent: tabWithinCell,
});

// Width of the controls column (thumbnail play button and two icon buttons), which is
// fixed by its renderer's content: 104px plus the cell's horizontal padding.
const CONTROLS_WIDTH = 136;
// The search results' controls have a third icon button, and room for a fourth (the
// similar-tracks warning) on any row, each 28px plus a 4px gap.
const SEARCH_CONTROLS_WIDTH = CONTROLS_WIDTH + 2 * 32;

// Narrow screens: App.css halves the cells' horizontal padding there, so the fixed
// columns shrink by as much, and the free-text columns may get narrower before the grid
// scrolls sideways. The selection column fits just its checkbox.
const COMPACT_PADDING_SAVING = CONTROLS_WIDTH - 120;
const COMPACT_FLEX_MIN_WIDTH = 100;
const compactColumns = (colDefs: ColDef[]): ColDef[] =>
  colDefs.map((c) =>
    c.field === "yt_id" && c.width
      ? { ...c, ...fixedWidth(c.width - COMPACT_PADDING_SAVING) }
      : c.initialFlex
        ? { ...c, minWidth: COMPACT_FLEX_MIN_WIDTH }
        : c,
  );
// Touch screens get taller rows, spacing out the rows' small buttons so a tap doesn't
// land on the neighboring row's.
const ROW_HEIGHT = 32;
const TOUCH_ROW_HEIGHT = 40;
const useRowHeight = () =>
  useMediaQuery("(pointer: coarse)") ? TOUCH_ROW_HEIGHT : ROW_HEIGHT;

// Space on a focused cell toggles its row's selection, and Shift+Space selects a range.
// ag-Grid only does so itself where a click selects the row too, or on the checkbox's cell.
const toggleRowOnSpace = (
  ev: CellKeyDownEvent<ITrack> | FullWidthCellKeyDownEvent<ITrack>,
) => {
  const key = ev.event as KeyboardEvent | null | undefined;
  if (key?.key !== " " || key.repeat) return;
  if (key.metaKey || key.ctrlKey || key.altKey) return;
  // Not a button in the cell, which Space activates.
  const cell = key.target;
  if (!(cell instanceof Element) || !cell.matches(".ag-cell")) return;
  if (cell.querySelector(".ag-selection-checkbox")) return;
  const checkbox = cell
    .closest(".ag-row")
    ?.querySelector(".ag-selection-checkbox input");
  if (checkbox) {
    // The checkbox also keeps track of where a range starts.
    checkbox.dispatchEvent(
      new MouseEvent("click", {
        bubbles: true,
        cancelable: true,
        shiftKey: key.shiftKey,
      }),
    );
  } else {
    // Its column is scrolled out of view.
    ev.node.setSelected(!ev.node.isSelected(), false, "spaceKey");
  }
};

const compactSelectionColumn: SelectionColumnDef = {
  width: 32,
  minWidth: 32,
  maxWidth: 32,
  resizable: false,
};

// Keyed by position: a track may credit an artist twice, and duplicate keys leave stale
// elements behind in cells that ag-Grid reuses for other rows.
const ArtistCellRenderer = (params: ICellRendererParams<ITrack, string[]>) => (
  <HStack as="span" gap={0} vAlign="center" height="100%">
    {(params.value ?? []).map((artist, index) => (
      <HStack as="span" key={index} gap={0} vAlign="center">
        {/* A middle dot, unlike a comma, sits evenly between the buttons' padding. Each
            name is its own button, so screen readers need no separator. */}
        {index > 0 && (
          <Text as="span" aria-hidden>
            ·
          </Text>
        )}
        <Button
          label={artist}
          variant="ghost"
          size="sm"
          onClick={(event) => {
            event.stopPropagation();
            params.context?.onArtistClick?.(artist);
          }}
        />
      </HStack>
    ))}
  </HStack>
);

const LabelCellRenderer = (params: ICellRendererParams<ITrack, string>) =>
  params.value ? (
    <Button
      label={params.value}
      variant="ghost"
      size="sm"
      onClick={(event) => {
        event.stopPropagation();
        params.context?.onLabelClick?.(params.value);
      }}
    />
  ) : null;

const RatingRenderer = (params: ICellRendererParams<ITrack, number>) =>
  params.data ? (
    <Rating
      enabled
      currentRating={params.value ?? undefined}
      label={`Rating for ${params.data.title}`}
      updateRating={(rating) => {
        params.node.setDataValue("rating", rating);
        params.context.updateRating(params.data?.yt_id, rating);
      }}
    />
  ) : null;

// Identifies a grid view by its filters and sort, as compared between a row request and
// the grid's current state.
const viewKey = (
  filterModel: unknown,
  sortModel: { colId: string; sort: string }[] | undefined,
) =>
  JSON.stringify([
    filterModel ?? {},
    (sortModel ?? []).map(({ colId, sort }) => [colId, sort]),
  ]);

// Overlays are module-level components so AG Grid does not remount them on every render.
const SearchingOverlay = () => <Spinner label="Searching for tracks…" />;

const NoSearchResultsOverlay = ({
  onExitSearch,
}: CustomNoRowsOverlayProps & { onExitSearch: () => void }) => (
  <EmptyState
    isCompact
    title="No tracks found"
    actions={<Button label="Back to collection" onClick={onExitSearch} />}
  />
);

const NoFilterMatchesOverlay = ({ api }: CustomNoRowsOverlayProps) => (
  <EmptyState
    isCompact
    title="No tracks match these filters"
    actions={
      <Button label="Clear filters" onClick={() => api.setFilterModel(null)} />
    }
  />
);

const openInYouTube = (id: string) =>
  window.open(
    `https://www.youtube.com/watch?v=${id}`,
    "_blank",
    "noopener,noreferrer",
  );

const openInSpotify = (id: string) =>
  window.open(
    `https://open.spotify.com/track/${encodeURIComponent(id)}`,
    "_blank",
    "noopener,noreferrer",
  );

// The track's YouTube thumbnail with a play triangle on it, which plays the track.
const ThumbnailPlayButton = ({
  track,
  onPlay,
}: {
  track: ITrack;
  onPlay: () => void;
}) => (
  <Tooltip content="Play">
    <button
      type="button"
      className="thumbnail-play-button"
      aria-label={`Play ${track.title}`}
      onClick={onPlay}
    >
      <img
        src={`https://i.ytimg.com/vi/${track.yt_id}/default.jpg`}
        alt=""
        loading="lazy"
      />
      <PlayIcon aria-hidden />
    </button>
  </Tooltip>
);

// A row's edit dialog, with the edited copy of its track. Each opening starts from the
// row's current track.
const RowEditDialog = ({
  data,
  context,
  isOpen,
  onOpenChange,
}: {
  data: ITrack;
  context: TracksGridContext;
  isOpen: boolean;
  onOpenChange: (isOpen: boolean) => void;
}) => {
  const [value, setValue] = useState(data);
  const [wasOpen, setWasOpen] = useState(isOpen);
  if (isOpen !== wasOpen) {
    setWasOpen(isOpen);
    if (isOpen) setValue(data);
  }

  // Compare by content: after every grid refresh `data` is a new but usually identical object,
  // and validating then would send a request for every visible row.
  const edited = useMemo(
    () => JSON.stringify(value) !== JSON.stringify(data),
    [value, data],
  );

  // The backend's verdict on a draft. It only counts for the draft it was given: any other
  // (a newer edit, or the track again after reopening) is unvalidated until its own reply.
  const [validation, setValidation] = useState<{
    draft: ITrack;
    isValid: boolean;
  }>();
  const isValid =
    edited && validation?.draft === value ? validation.isValid : null;

  useEffect(() => {
    if (!isOpen || !edited) return;
    // A reply that arrives after the dialog closed or the draft changed is ignored.
    let current = true;
    context.requestReply({ type: "validate-track", track: value }, (msg) => {
      if (current && "is_valid" in msg) {
        setValidation({ draft: value, isValid: msg.is_valid });
      }
    });
    return () => {
      current = false;
    };
  }, [isOpen, edited, value, context]);

  const commit = useCallback(() => {
    context.sendMsg({ type: "update-track", old: data, new: value });
  }, [context, data, value]);

  const resetValue = useCallback(() => {
    setValue(data);
  }, [data]);

  return (
    <EditTrackDialog
      isOpen={isOpen}
      onOpenChange={onOpenChange}
      isValid={isValid}
      value={value}
      setValue={setValue}
      commit={commit}
      resetValue={resetValue}
      requestReply={context.requestReply}
    />
  );
};

const PlayControlRenderer: React.FC<
  CustomCellRendererProps<ITrack, unknown, TracksGridContext>
> = (params) => {
  const { data, context } = params;

  const handlePlay = useCallback(() => {
    if (data) {
      context.playId(data.yt_id);
    }
  }, [context, data]);

  // The edit dialog is mounted on its first opening, not with the row: a closed Astryx
  // Dialog still renders its whole form (some 430 components), which made every row
  // mount slowly, e.g. when scrolling or making the window taller.
  const [editOpen, setEditOpen] = useState<boolean>();

  if (!data) return null;

  return (
    <HStack gap={1} vAlign="center">
      <ThumbnailPlayButton track={data} onPlay={handlePlay} />
      <AudioCacheButton id={data.yt_id} onDownload={context.downloadAudio} />
      <DropdownMenu
        hasChevron={false}
        button={{
          label: `Options for ${data.title}`,
          icon: <HamburgerMenuIcon />,
          isIconOnly: true,
          variant: "ghost",
          size: "sm",
          tooltip: "Track options",
        }}
        items={[
          {
            label: "Edit",
            icon: <Pencil1Icon />,
            onClick: () => setEditOpen(true),
          },
          {
            label: "Find similar songs on Shazam",
            icon: <ShazamIcon size={15} />,
            onClick: () => context.onShazamSimilar(data),
          },
          {
            label: "Open in YouTube",
            icon: <YouTubeIcon size={15} />,
            onClick: () => openInYouTube(data.yt_id),
          },
          ...(data.sp_id
            ? [
                {
                  label: "Open in Spotify",
                  icon: <SpotifyIcon size={15} />,
                  onClick: () => openInSpotify(data.sp_id!),
                },
              ]
            : []),
        ]}
      />
      {editOpen !== undefined && (
        <RowEditDialog
          data={data}
          context={context}
          isOpen={editOpen}
          onOpenChange={setEditOpen}
        />
      )}
    </HStack>
  );
};

const SearchPlayControlRenderer: React.FC<
  CustomCellRendererProps<ITrack, ITrack, SearchResultsGridContext>
> = (params) => {
  const { data, context } = params;

  const handlePlay = useCallback(() => {
    if (data) {
      context.dispatch({ type: "track-info", track: data });
      // By result, not video: results can share one (see `set-search-result-video`).
      const idx = context.tracks.findIndex(
        (t) => t.result_id === data.result_id,
      );
      const queue = context.tracks.slice(idx >= 0 ? idx : 0);
      context.dispatch({
        type: "set-playlist",
        ids: queue.map((t) => t.yt_id),
        // One per entry, so the two stay aligned.
        result_ids: queue.map((t) => t.result_id),
      });
      context.playId(data.yt_id);
    }
  }, [data, context]);

  const exists = !!data && context.inCollection.current.has(data.yt_id);
  const similar =
    data?.result_id !== undefined
      ? context.similar.current.get(data.result_id)
      : undefined;

  const handleAdd = useCallback(() => {
    if (data) {
      context.addTrack(data);
    }
  }, [data, context]);

  if (!data) return null;

  return (
    <HStack gap={1} vAlign="center">
      <ThumbnailPlayButton track={data} onPlay={handlePlay} />
      <AudioCacheButton id={data.yt_id} onDownload={context.downloadAudio} />
      <DropdownMenu
        hasChevron={false}
        button={{
          label: `Options for ${data.title}`,
          icon: <HamburgerMenuIcon />,
          isIconOnly: true,
          variant: "ghost",
          size: "sm",
          tooltip: "Track options",
        }}
        items={[
          {
            label: "Change YouTube video…",
            icon: <VideoIcon />,
            onClick: () => context.onChangeVideo(data),
          },
          {
            label: "Open in YouTube",
            icon: <YouTubeIcon size={15} />,
            onClick: () => openInYouTube(data.yt_id),
          },
          ...(data.sp_id
            ? [
                {
                  label: "Open in Spotify",
                  icon: <SpotifyIcon size={15} />,
                  onClick: () => openInSpotify(data.sp_id!),
                },
              ]
            : []),
        ]}
      />
      {exists ? (
        // A status, not a disabled "+": a different glyph and color read at a glance in a
        // single row, where a dimmed button only stands out next to an enabled one.
        <Tooltip
          content="Track exists in collection"
          hasHoverIndication={false}
        >
          <HStack width="var(--spacing-7)" hAlign="center" vAlign="center">
            <Icon
              icon="success"
              color="success"
              size="sm"
              label="Track exists in collection"
            />
          </HStack>
        </Tooltip>
      ) : (
        <IconButton
          variant="secondary"
          size="sm"
          onClick={handleAdd}
          label="Add to collection"
          tooltip="Add to collection"
          icon={<PlusIcon />}
        />
      )}
      {/* After Add, so the add buttons line up across rows. */}
      {(similar || data.version_unconfirmed) && (
        <SearchResultWarning track={data} similar={similar} />
      )}
    </HStack>
  );
};

// ag-Grid themes itself, so follow the effective Astryx mode (which resolves
// "system" to the OS preference and tracks changes to it).
function useGridTheme() {
  const { mode } = useTheme();
  return useMemo(
    () =>
      mode === "dark" ? themeQuartz.withPart(colorSchemeDark) : themeQuartz,
    [mode],
  );
}

interface SearchResultsGridProps {
  // Chart results (Beatport/Traxsource top 100) get a chart-position column and are sorted by it.
  // Read on mount only — remount the grid (via `key`) when it changes.
  isChart?: boolean;
  isSearching: boolean;
  onExitSearch: () => void;
  gridRef: React.RefObject<AgGridReact<ITrack> | null>;
  currentId?: string;
  // The playing result, when playing a queue of search results: results can share a video,
  // so `currentId` alone may match several rows.
  currentResultId?: number;
  playId: (id: string) => void;
  requestReply: RequestReply;
  dispatch: Dispatch<Action>;
  tracks?: ITrack[];
  lastCollectionUpdate?: number;
  // The open collection's path, whose tracks the results are compared with.
  collection?: string;
  onArtistClick: (name: string) => void;
  onLabelClick: (name: string) => void;
  addTrack: (track: ITrack) => void;
  downloadAudio: (id: string) => void;
  // Scrolls the playing track into view (the floating "show playing track" button).
  onShowCurrent: () => void;
  isCompact?: boolean;
}

type SearchResultsGridContext = {
  playId: (id: string) => void;
  requestReply: RequestReply;
  // Result ids already in the collection. A stable ref, so updating it doesn't replace the
  // grid context; cells are refreshed explicitly instead.
  inCollection: RefObject<Set<string>>;
  // Like `inCollection`: collection tracks that look like the same recording, by `result_id`.
  similar: RefObject<Map<number, ITrack[]>>;
  dispatch: Dispatch<Action>;
  onArtistClick: (name: string) => void;
  onLabelClick: (name: string) => void;
  addTrack: (track: ITrack) => void;
  downloadAudio: (id: string) => void;
  // Opens the dialog to pick another YouTube video for a result.
  onChangeVideo: (track: ITrack) => void;
  tracks: ITrack[];
};

export const SearchResultsGrid = ({
  gridRef,
  currentId,
  currentResultId,
  playId,
  requestReply,
  dispatch,
  tracks,
  lastCollectionUpdate,
  collection,
  onArtistClick,
  onLabelClick,
  addTrack,
  downloadAudio,
  isChart = false,
  isSearching,
  onExitSearch,
  onShowCurrent,
  isCompact = false,
}: SearchResultsGridProps) => {
  const [colDefs] = useState<ColDef[]>(() => [
    ...(isChart
      ? [
          {
            field: "chart_position",
            headerName: "#",
            headerTooltip: "Chart position",
            sortable: true,
            initialSort: "asc",
            ...fixedWidth(72),
            cellStyle: { textAlign: "right" },
          } satisfies ColDef,
        ]
      : []),
    {
      field: "yt_id",
      headerName: "",
      cellRenderer: SearchPlayControlRenderer,
      ...controlsColumn(SEARCH_CONTROLS_WIDTH),
    },
    {
      field: "title",
      headerName: "Title",
      filter: true,
      ...flexWidth(3),
    },
    {
      field: "mix_name",
      headerName: "Mix",
      filter: true,
      ...compactWidth(120),
    },
    {
      field: "artists",
      headerName: "Artist",
      filter: true,
      type: "artists",
      cellRenderer: ArtistCellRenderer,
      ...flexWidth(3),
    },
    {
      field: "label",
      headerName: "Label",
      filter: true,
      cellRenderer: LabelCellRenderer,
      ...flexWidth(2),
    },
    {
      field: "release_date",
      headerName: "Release",
      sortable: true,
      initialSort: isChart ? undefined : "desc",
      filter: true,
      ...fixedWidth(130),
    },
    {
      field: "genre",
      headerName: "Genre",
      filter: true,
      ...fixedWidth(130),
    },
    {
      field: "bpm",
      headerName: "BPM",
      filter: true,
      ...fixedWidth(80),
      cellStyle: { textAlign: "right" },
    },
    {
      field: "source",
      headerName: "Source",
      filter: true,
      ...compactWidth(120),
      valueFormatter: (params: ValueFormatterParams<ITrack, string>) => {
        switch (params.value) {
          case "beatport":
            return "Beatport";
          case "soundcloud":
            return "SoundCloud";
          case "volumo":
            return "Volumo";
          case "traxsource":
            return "Traxsource";
          case "spotify":
            return "Spotify";
          case "apple-music":
            return "Apple Music";
          case "shazam":
            return "Shazam";
          default:
            return params.value ?? "";
        }
      },
    },
  ]);

  const rowSelection = useMemo<RowSelectionOptions>(() => {
    return {
      mode: "multiRow",
    };
  }, []);

  const columnDefs = useMemo(
    () => (isCompact ? compactColumns(colDefs) : colDefs),
    [colDefs, isCompact],
  );

  const theme = useGridTheme();
  const rowHeight = useRowHeight();

  const columnTypes = useMemo(() => {
    return {
      artists: {
        valueFormatter: (params: ValueFormatterParams<ITrack, string[]>) => {
          return params.value?.join(", ") ?? "";
        },
      },
    };
  }, []);

  const onSelectionChanged = useCallback(
    (ev: SelectionChangedEvent<ITrack>) => {
      dispatch({
        type: "search-results-selection-changed",
        selected:
          ev.selectedNodes
            ?.map((node) => node.data)
            .filter((data) => data !== undefined) ?? [],
      });
    },
    [dispatch],
  );

  const isCurrent = useMemo(
    () =>
      currentResultId !== undefined
        ? (track: ITrack) => track.result_id === currentResultId
        : currentId
          ? (track: ITrack) => track.yt_id === currentId
          : undefined,
    [currentId, currentResultId],
  );

  const rowClassRules = useMemo(() => {
    return {
      "progress-bar": (params: RowClassParams<ITrack>) =>
        !!params.data && !!isCurrent?.(params.data),
    };
  }, [isCurrent]);
  const getRowStyle = useCallback(
    (params: RowClassParams<ITrack>) =>
      params.data && isCurrent?.(params.data)
        ? rowProgressStyle(params.data.yt_id)
        : undefined,
    [isCurrent],
  );

  useEffect(() => {
    gridRef.current?.api?.redrawRows();
  }, [isCurrent, gridRef]);

  // One batched lookup for all results instead of one request per row. Results stream in one
  // at a time, so the lookup is debounced.
  const inCollection = useRef<Set<string>>(new Set());
  // Collection tracks like each result, by `result_id`, for results that have any.
  const similar = useRef<Map<number, ITrack[]>>(new Map());
  const resultIds = useMemo(() => (tracks ?? []).map((t) => t.yt_id), [tracks]);
  useEffect(() => {
    if (resultIds.length === 0) return;
    let cancelled = false;
    const timer = setTimeout(() => {
      requestReply(
        { type: "collection-contains-ids", yt_ids: resultIds },
        (msg) => {
          if (cancelled || !("contained" in msg)) return;
          inCollection.current = new Set(msg.contained);
          gridRef.current?.api?.refreshCells({
            columns: ["yt_id"],
            force: true,
          });
        },
      );
    }, 250);
    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
  }, [resultIds, lastCollectionUpdate, requestReply, gridRef]);

  // Kept apart from the lookup above so that its warnings belong to `collection`: they're
  // cleared as soon as another collection (or none) is open, rather than when a reply comes.
  const similarCollection = useRef(collection);
  useEffect(() => {
    const refresh = () =>
      gridRef.current?.api?.refreshCells({ columns: ["yt_id"], force: true });
    if (similarCollection.current !== collection) {
      similarCollection.current = collection;
      similar.current = new Map();
      refresh();
    }
    if (!collection || !tracks?.length) return;
    let cancelled = false;
    const timer = setTimeout(() => {
      const queried = tracks;
      requestReply(
        {
          type: "find-similar-tracks",
          collection,
          tracks: queried.map(
            ({ yt_id, title, mix_name, artists, bp_id, sp_id }) => ({
              yt_id,
              title,
              mix_name,
              artists,
              bp_id,
              sp_id,
            }),
          ),
        },
        (msg) => {
          if (cancelled || !("similar" in msg)) return;
          const found = new Map<number, ITrack[]>();
          queried.forEach((t, i) => {
            const tracks = msg.similar[i];
            if (t.result_id !== undefined && tracks?.length)
              found.set(t.result_id, tracks);
          });
          similar.current = found;
          refresh();
        },
      );
    }, 250);
    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
  }, [tracks, collection, lastCollectionUpdate, requestReply, gridRef]);

  const [changingVideo, setChangingVideo] = useState<ITrack | null>(null);
  const changeVideo = useCallback(
    (track: ITrack, yt_id: string) => {
      if (track.result_id === undefined) return;
      dispatch({
        type: "set-search-result-video",
        result_id: track.result_id,
        yt_id,
      });
    },
    [dispatch],
  );

  const context: SearchResultsGridContext = useMemo(() => {
    return {
      requestReply,
      playId,
      inCollection,
      similar,
      dispatch,
      onArtistClick,
      onLabelClick,
      addTrack,
      downloadAudio,
      onChangeVideo: setChangingVideo,
      tracks: tracks ?? [],
    };
  }, [
    requestReply,
    playId,
    dispatch,
    onArtistClick,
    onLabelClick,
    addTrack,
    downloadAudio,
    tracks,
  ]);

  // Not from `yt_id`, which changing a result's video changes: the row (and its selection)
  // must stay the same.
  const getRowId = useCallback(
    (params: GetRowIdParams<ITrack>) => String(params.data.result_id),
    [],
  );

  const noRowsOverlayParams = useMemo(() => ({ onExitSearch }), [onExitSearch]);

  const { scrolledDown, currentVisible, gridEvents } = useGridScrollState(
    gridRef,
    isCurrent,
  );
  // Only offered when the playing track is one of the results.
  const currentInResults = !!isCurrent && !!tracks?.some(isCurrent);

  return (
    <StackItem size="fill" className="grid">
      <AgGridReact<ITrack>
        {...gridEvents}
        rowData={tracks}
        loading={isSearching && !tracks?.length}
        loadingOverlayComponent={SearchingOverlay}
        noRowsOverlayComponent={NoSearchResultsOverlay}
        noRowsOverlayComponentParams={noRowsOverlayParams}
        theme={theme}
        ref={gridRef}
        rowModelType={"clientSide"}
        getRowId={getRowId}
        columnTypes={columnTypes}
        columnDefs={columnDefs}
        // Keep columns the user moved where they are when the definitions change.
        maintainColumnOrder
        rowSelection={rowSelection}
        selectionColumnDef={isCompact ? compactSelectionColumn : undefined}
        rowClassRules={rowClassRules}
        getRowStyle={getRowStyle}
        rowHeight={rowHeight}
        context={context}
        onSelectionChanged={onSelectionChanged}
        onCellKeyDown={toggleRowOnSpace}
        onColumnResized={keepFlexAfterResize}
        onGridSizeChanged={refitFlexColumns}
      />
      <GridScrollButtons
        showTop={scrolledDown}
        showCurrent={currentInResults && !currentVisible}
        onTop={() => scrollGridToTop(gridRef.current?.api)}
        onShowCurrent={onShowCurrent}
      />
      <ChangeVideoDialog
        track={changingVideo}
        onClose={() => setChangingVideo(null)}
        onChange={changeVideo}
        requestReply={requestReply}
      />
    </StackItem>
  );
};

type ToggleableColumn = {
  colId: string;
  headerName: string;
  visible: boolean;
};

type ColumnsMenuProps = {
  gridRef: React.RefObject<AgGridReact<ITrack> | null>;
  onReset: () => void;
};

export const ColumnsMenu = ({ gridRef, onReset }: ColumnsMenuProps) => {
  const [columns, setColumns] = useState<ToggleableColumn[]>([]);
  const [isOpen, setIsOpen] = useState(false);

  const refreshColumns = useCallback(() => {
    const api = gridRef.current?.api;
    if (!api) return;

    const headerNames = new Map<string, string>();
    for (const def of (api.getColumnDefs() ?? []) as ColDef[]) {
      if (def.field && def.headerName) {
        headerNames.set(def.field, def.headerName);
      }
    }

    setColumns(
      api.getColumnState().flatMap((s) => {
        const headerName = headerNames.get(s.colId);
        return headerName
          ? [{ colId: s.colId, headerName, visible: !s.hide }]
          : [];
      }),
    );
  }, [gridRef]);

  const toggleColumn = useCallback(
    (colId: string, visible: boolean) => {
      gridRef.current?.api.setColumnsVisible([colId], visible);
      refreshColumns();
    },
    [gridRef, refreshColumns],
  );

  // DropdownMenu only fires onOpenChange when its open state is controlled,
  // so keep it controlled to re-read column state each time the menu opens.
  const handleOpenChange = useCallback(
    (open: boolean) => {
      if (open) refreshColumns();
      setIsOpen(open);
    },
    [refreshColumns],
  );

  return (
    <DropdownMenu
      hasChevron={false}
      isMenuOpen={isOpen}
      onOpenChange={handleOpenChange}
      button={{
        label: "Columns",
        className: "columns-menu",
        icon: <Columns3Cog size="1em" aria-hidden />,
        isIconOnly: true,
        variant: "ghost",
        tooltip: "Columns",
      }}
    >
      {columns.map((c) => (
        <DropdownMenuCheckboxItem
          key={c.colId}
          label={c.headerName}
          value={c.visible}
          onChange={(checked) => toggleColumn(c.colId, checked)}
        />
      ))}
      <Divider />
      <DropdownMenuItem label="Reset columns" onClick={onReset} />
    </DropdownMenu>
  );
};

interface TracksGridProps {
  gridRef: React.RefObject<AgGridReact<ITrack> | null>;
  currentId?: string;
  playId: (id: string) => void;
  updateRating: (yt_id: string, rating: number | null) => void;
  requestReply: RequestReply;
  sendMsg: (msg: ClientMsg) => void;
  setGridReady: (ready: boolean) => void;
  // The state to start from, read when the grid mounts.
  loadInitialState: () => GridState | undefined;
  onStateUpdate: (event: StateUpdatedEvent<ITrack>) => void;
  onRowCountChange?: (count: number) => void;
  onSelectionChanged: (event: SelectionChangedEvent<ITrack>) => void;
  // Called after a block of rows has loaded into the grid.
  onRowsLoaded: () => void;
  onFilterChanged: () => void;
  // Cmd/Ctrl+A, which ag-Grid can't do itself with the infinite row model.
  onSelectAll: () => void;
  onArtistClick: (name: string) => void;
  onLabelClick: (name: string) => void;
  onShazamSimilar: (track: ITrack) => void;
  downloadAudio: (id: string) => void;
  // Scrolls the playing track into view (the floating "show playing track" button).
  onShowCurrent: () => void;
  isCompact?: boolean;
}

type TracksGridContext = {
  playId: (id: string) => void;
  requestReply: RequestReply;
  updateRating: (yt_id: string, rating: number | null) => void;
  sendMsg: (msg: ClientMsg) => void;
  onArtistClick: (name: string) => void;
  onLabelClick: (name: string) => void;
  onShazamSimilar: (track: ITrack) => void;
  downloadAudio: (id: string) => void;
};

export const TracksGrid = ({
  gridRef,
  currentId,
  playId,
  updateRating,
  requestReply,
  sendMsg,
  setGridReady,
  loadInitialState,
  onStateUpdate,
  onRowCountChange,
  onSelectionChanged,
  onRowsLoaded,
  onFilterChanged,
  onSelectAll,
  onArtistClick,
  onLabelClick,
  onShazamSimilar,
  downloadAudio,
  onShowCurrent,
  isCompact = false,
}: TracksGridProps) => {
  const [initialState] = useState(loadInitialState);
  const [colDefs] = useState<ColDef[]>([
    {
      field: "yt_id",
      headerName: "",
      cellRenderer: PlayControlRenderer,
      sortable: false,
      ...controlsColumn(CONTROLS_WIDTH),
    },
    {
      field: "title",
      headerName: trackHeaders.title,
      filter: true,
      ...flexWidth(3),
    },
    {
      field: "artists",
      headerName: trackHeaders.artists,
      filter: true,
      type: "artists",
      cellRenderer: ArtistCellRenderer,
      ...flexWidth(3),
    },
    {
      field: "label",
      headerName: trackHeaders.label,
      filter: true,
      cellRenderer: LabelCellRenderer,
      ...flexWidth(2),
    },
    {
      field: "release_date",
      headerName: trackHeaders.release_date,
      sortable: true,
      initialSort: TRACKS_DEFAULT_SORT[0].sort,
      filter: "agDateColumnFilter",
      ...fixedWidth(130),
    },
    {
      field: "genre",
      headerName: trackHeaders.genre,
      filter: true,
      ...fixedWidth(200),
    },
    {
      field: "bpm",
      headerName: trackHeaders.bpm,
      filter: "agNumberColumnFilter",
      ...fixedWidth(80),
      cellStyle: { textAlign: "right" },
    },
    {
      field: "key",
      headerName: trackHeaders.key,
      filter: true,
      ...fixedWidth(100),
    },
    {
      field: "rating",
      headerName: trackHeaders.rating,
      filter: "agNumberColumnFilter",
      cellRenderer: RatingRenderer,
      ...fixedWidth(200),
    },
    {
      field: "play_count",
      headerName: trackHeaders.play_count,
      filter: "agNumberColumnFilter",
      ...compactWidth(90),
      cellStyle: { textAlign: "right" },
    },
    {
      field: "last_played",
      headerName: trackHeaders.last_played,
      filter: true,
      ...fixedWidth(130),
    },
    {
      field: "bp_id",
      headerName: trackHeaders.bp_id,
      filter: "agNumberColumnFilter",
      initialWidth: 120,
      initialHide: true,
    },
    {
      field: "sp_id",
      headerName: trackHeaders.sp_id,
      filter: true,
      initialWidth: 120,
      initialHide: true,
    },
    {
      field: "mb_id",
      headerName: trackHeaders.mb_id,
      filter: true,
      initialWidth: 150,
      initialHide: true,
    },
  ]);

  const restored = useMemo(
    () => initialState && restoreFlexColumns(initialState, colDefs),
    [initialState, colDefs],
  );

  const rowSelection = useMemo<RowSelectionOptions>(() => {
    return {
      mode: "multiRow",
      headerCheckbox: false,
    };
  }, []);

  const columnDefs = useMemo(
    () => (isCompact ? compactColumns(colDefs) : colDefs),
    [colDefs, isCompact],
  );

  const defaultColDef = useMemo<ColDef>(() => {
    return {
      filterParams: {
        buttons: ["clear"],
      },
    };
  }, []);

  const theme = useGridTheme();
  const rowHeight = useRowHeight();

  const columnTypes = useMemo(() => {
    return {
      artists: {
        valueFormatter: (params: ValueFormatterParams<ITrack, string[]>) => {
          return params.value?.join(", ") ?? "";
        },
      },
    };
  }, []);

  const dataSource = useMemo<IDatasource>(() => {
    return {
      rowCount: undefined,
      getRows: (params: IGetRowsParams<ITrack>) =>
        // Filters and sort can change together (resetting them, opening a playlist), and
        // the grid asks for rows after each change. Wait for the changes to settle and
        // skip a request whose view is already gone: the grid has discarded its block.
        queueMicrotask(() => {
          const api = gridRef.current?.api;
          if (
            api &&
            viewKey(params.filterModel, params.sortModel) !==
              viewKey(api.getFilterModel(), api.getState().sort?.sortModel)
          ) {
            logger.debug("skipping rows for a superseded view");
            return;
          }
          logger.debug(
            "asking for " + params.startRow + " to " + params.endRow,
          );
          requestReply(
            { type: "get-rows", ...params },
            function (msg: ServerMsg | { type: string }) {
              if ("rows" in msg) {
                params.successCallback(msg.rows, msg.last_row);
                onRowsLoaded();
                if (msg.last_row !== undefined) {
                  onRowCountChange?.(msg.last_row);
                  if (msg.last_row === 0)
                    gridRef.current?.api.showNoRowsOverlay();
                  else gridRef.current?.api.hideOverlay();
                }
              } else {
                params.failCallback();
              }
            },
            3000,
          );
        }),
    };
  }, [requestReply, onRowCountChange, onRowsLoaded, gridRef]);

  const rowClassRules = useMemo(() => {
    return {
      "progress-bar": (params: RowClassParams<ITrack>) => {
        return Boolean(currentId && params.data?.yt_id === currentId);
      },
    };
  }, [currentId]);
  const getRowStyle = useCallback(
    (params: RowClassParams<ITrack>) =>
      currentId && params.data?.yt_id === currentId
        ? rowProgressStyle(currentId)
        : undefined,
    [currentId],
  );

  const updateRatingAndRefresh = useCallback(
    (yt_id: string, rating: number | null) => {
      updateRating(yt_id, rating);
      gridRef.current?.api.refreshInfiniteCache();
    },
    [updateRating, gridRef],
  );

  const context: TracksGridContext = useMemo(() => {
    return {
      updateRating: updateRatingAndRefresh,
      requestReply,
      playId,
      sendMsg,
      onArtistClick,
      onLabelClick,
      onShazamSimilar,
      downloadAudio,
    };
  }, [
    updateRatingAndRefresh,
    requestReply,
    playId,
    sendMsg,
    onArtistClick,
    onLabelClick,
    onShazamSimilar,
    downloadAudio,
  ]);

  const onCellKeyDown = useCallback(
    (ev: CellKeyDownEvent<ITrack> | FullWidthCellKeyDownEvent<ITrack>) => {
      const key = ev.event as KeyboardEvent | null | undefined;
      if (
        key &&
        (key.metaKey || key.ctrlKey) &&
        !key.altKey &&
        !key.shiftKey &&
        key.key.toLowerCase() === "a"
      ) {
        onSelectAll();
      }
      toggleRowOnSpace(ev);
    },
    [onSelectAll],
  );

  const getRowId = useCallback(
    (params: GetRowIdParams<ITrack>) =>
      `${params.data.yt_id}:${params.data.bp_id}:${params.data.sp_id}:${params.data.mb_id}`,
    [],
  );

  const restoredWeights = restored?.weights;
  const onGridReady = useCallback(
    ({ api }: GridReadyEvent<ITrack>) => {
      seedFlexWeights(api, restoredWeights);
      setGridReady(true);
    },
    [setGridReady, restoredWeights],
  );

  const onStateUpdate0 = useCallback(
    (ev: StateUpdatedEvent<ITrack>) => onStateUpdate(ev),
    [onStateUpdate],
  );

  const isCurrent = useMemo(
    () =>
      currentId ? (track: ITrack) => track.yt_id === currentId : undefined,
    [currentId],
  );
  const { scrolledDown, currentVisible, gridEvents } = useGridScrollState(
    gridRef,
    isCurrent,
  );

  return (
    <StackItem size="fill" className="grid">
      <AgGridReact<ITrack>
        {...gridEvents}
        theme={theme}
        onGridReady={onGridReady}
        ref={gridRef}
        columnTypes={columnTypes}
        rowClassRules={rowClassRules}
        getRowStyle={getRowStyle}
        initialState={restored?.state}
        onStateUpdated={onStateUpdate0}
        onColumnResized={keepFlexAfterResize}
        onGridSizeChanged={refitFlexColumns}
        columnDefs={columnDefs}
        // Keep columns the user moved where they are when the definitions change.
        maintainColumnOrder
        defaultColDef={defaultColDef}
        rowSelection={rowSelection}
        selectionColumnDef={isCompact ? compactSelectionColumn : undefined}
        rowHeight={rowHeight}
        getRowId={getRowId}
        context={context}
        rowBuffer={10}
        rowModelType={"infinite"}
        cacheBlockSize={100}
        maxConcurrentDatasourceRequests={4}
        infiniteInitialRowCount={1000}
        maxBlocksInCache={10}
        noRowsOverlayComponent={NoFilterMatchesOverlay}
        datasource={dataSource}
        onSelectionChanged={onSelectionChanged}
        onFilterChanged={onFilterChanged}
        onCellKeyDown={onCellKeyDown}
      />
      <GridScrollButtons
        showTop={scrolledDown}
        showCurrent={!!currentId && !currentVisible}
        onTop={() => scrollGridToTop(gridRef.current?.api)}
        onShowCurrent={onShowCurrent}
      />
    </StackItem>
  );
};
