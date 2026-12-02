import {
  DropdownMenu,
  DropdownMenuItem,
  DropdownMenuRadioGroup,
  DropdownMenuRadioItem,
} from "@astryxdesign/core/DropdownMenu";
import { Divider } from "@astryxdesign/core/Divider";
import { StatusDot } from "@astryxdesign/core/StatusDot";
import {
  BookmarkIcon,
  GearIcon,
  ListBulletIcon,
  ResetIcon,
} from "@radix-ui/react-icons";
import { MenuHeading } from "./Menu.tsx";
import { collectionLabel } from "./CollectionSelector.tsx";
import type { IPlaylist } from "./Types.tsx";

type PlaylistMenuProps = {
  playlists: IPlaylist[];
  /** The playlist whose view is shown, if any. */
  active?: IPlaylist;
  /** Whether the view's filters or sorting differ from the active playlist's. */
  isModified: boolean;
  /** Whether a playlist's last sync failed. */
  hasSyncErrors: boolean;
  canSave: boolean;
  onSelect: (playlist: IPlaylist) => void;
  /** Leaves any active playlist and resets filters and sorting. */
  onSelectNone: () => void;
  onSaveAs: () => void;
  onSaveChanges: () => void;
  onRevert: () => void;
  onManage: () => void;
};

// Playlist ids are UUIDs, so they can't clash with this.
const NO_PLAYLIST = "";

/** Opens, saves and manages dynamic playlists: saved views of a collection. */
function PlaylistMenu({
  playlists,
  active,
  isModified,
  hasSyncErrors,
  canSave,
  onSelect,
  onSelectNone,
  onSaveAs,
  onSaveChanges,
  onRevert,
  onManage,
}: PlaylistMenuProps) {
  const label = active
    ? `${active.name}${isModified ? " (modified)" : ""}`
    : "Playlists";
  const viewTooltip = active
    ? `Playlist ${active.name}${isModified ? ", with changed filters or sorting" : ""}`
    : "Saved views of your collections, which can be kept in sync with Spotify and YouTube";
  const tooltip = hasSyncErrors
    ? `${active ? `${viewTooltip}. ` : ""}A playlist failed to sync: see Manage playlists.`
    : viewTooltip;
  // Without a playlist the label adds nothing to the icon and tooltip.
  const isIconOnly = !active;
  const errorDot = (
    <StatusDot variant="error" label="A playlist failed to sync" />
  );
  return (
    <DropdownMenu
      menuWidth={300}
      button={{
        label,
        isIconOnly,
        variant: "ghost",
        style: { maxWidth: "100%" },
        tooltip,
        // Alone, the icon keeps saying what the button is, with the error dot
        // in its corner (as on the nav bar's account buttons); beside the
        // label, the dot takes the icon's place.
        className: isIconOnly ? "status-dot-button" : undefined,
        icon: !hasSyncErrors ? (
          <ListBulletIcon />
        ) : isIconOnly ? (
          <>
            <ListBulletIcon />
            {errorDot}
          </>
        ) : (
          errorDot
        ),
      }}
    >
      {playlists.length > 0 && (
        <>
          <MenuHeading>Playlists</MenuHeading>
          <DropdownMenuRadioGroup
            label="Playlists"
            value={active?.id ?? NO_PLAYLIST}
            onChange={(id) => {
              if (id === NO_PLAYLIST) {
                onSelectNone();
                return;
              }
              const playlist = playlists.find((p) => p.id === id);
              if (playlist) onSelect(playlist);
            }}
          >
            <DropdownMenuRadioItem
              value={NO_PLAYLIST}
              label="No playlist"
              description="All tracks, unfiltered"
            />
            {playlists.map((p) => (
              <DropdownMenuRadioItem
                key={p.id}
                value={p.id}
                label={p.name}
                description={collectionLabel(p.collection)}
              />
            ))}
          </DropdownMenuRadioGroup>
          <Divider />
        </>
      )}
      {active && isModified && (
        <>
          <DropdownMenuItem
            icon={<BookmarkIcon />}
            label={`Save changes to ${active.name}`}
            onClick={onSaveChanges}
          />
          <DropdownMenuItem
            icon={<ResetIcon />}
            label={`Revert to ${active.name}`}
            onClick={onRevert}
          />
        </>
      )}
      <DropdownMenuItem
        icon={<BookmarkIcon />}
        label="Save current view as playlist…"
        isDisabled={!canSave}
        onClick={onSaveAs}
      />
      <DropdownMenuItem
        icon={<GearIcon />}
        label="Manage playlists…"
        description={hasSyncErrors ? "A playlist failed to sync" : undefined}
        endContent={
          // The description carries the error for screen readers.
          hasSyncErrors && (
            <StatusDot variant="error" label="Sync failed" aria-hidden />
          )
        }
        isDisabled={playlists.length === 0}
        onClick={onManage}
      />
    </DropdownMenu>
  );
}

export default PlaylistMenu;
