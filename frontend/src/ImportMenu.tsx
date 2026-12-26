import { useState } from "react";
import { DropdownMenu } from "@astryxdesign/core/DropdownMenu";
import { Download } from "lucide-react";
import ImportDialog from "./ImportDialog.tsx";
import ImportJsonDialog from "./ImportJsonDialog.tsx";
import YouTubePlaylistImportDialog from "./YouTubePlaylistImportDialog.tsx";
import YouTubeVideoImportDialog from "./YouTubeVideoImportDialog.tsx";
import type { ImportSource } from "./ImportDialog.tsx";
import type { ICollection, ITrack, RequestReply } from "./Types.tsx";

type ImportMenuProps = {
  setImportFrom: (path: string) => void;
  importFrom: string;
  setKeepUserData: (keep: boolean) => void;
  keepUserData: boolean;
  doImport: () => void;
  isValidImportFrom?: boolean;
  /** Other collections in the current repo (the open one excluded). */
  repoCollections: ICollection[];
  requestReply: RequestReply;
  onYouTubeImport: (name: string, tracks: ITrack[]) => void;
  collection?: string;
  onAddVideo: (track: ITrack, collection: string) => void;
  /** Imports a JSON file of exported tracks into the open collection; see `ImportJsonDialog`. */
  onJsonImport: (data: unknown, keepUserData: boolean) => Promise<void>;
  isConnected: boolean;
  isIconOnly?: boolean;
};

export default function ImportMenu({
  setImportFrom,
  importFrom,
  setKeepUserData,
  keepUserData,
  doImport,
  isValidImportFrom,
  repoCollections,
  requestReply,
  onYouTubeImport,
  collection,
  onAddVideo,
  onJsonImport,
  isConnected,
  isIconOnly = false,
}: ImportMenuProps) {
  const [collectionOpen, setCollectionOpen] = useState(false);
  const [source, setSource] = useState<ImportSource>("path");
  const [youtubeOpen, setYoutubeOpen] = useState(false);
  const [videoCollection, setVideoCollection] = useState<string>();
  if (videoCollection && videoCollection !== collection)
    setVideoCollection(undefined);
  const [jsonOpen, setJsonOpen] = useState(false);

  const openCollectionImport = (src: ImportSource) => {
    // Start from a clean source so a path typed in one mode doesn't leak into the other.
    if (src !== source) setImportFrom("");
    setSource(src);
    setCollectionOpen(true);
  };

  return (
    <>
      <DropdownMenu
        hasChevron={false}
        button={{
          label: "Import tracks",
          icon: <Download size="1em" aria-hidden />,
          isIconOnly,
          variant: "ghost",
          tooltip: "Import tracks",
        }}
        items={[
          {
            label: "Collection in this repo",
            onClick: () => openCollectionImport("repo"),
            isDisabled: repoCollections.length === 0,
          },
          {
            label: "Collection file or URL",
            onClick: () => openCollectionImport("path"),
          },
          {
            label: "JSON file",
            onClick: () => setJsonOpen(true),
          },
          {
            label: "YouTube video",
            isDisabled: !collection || !isConnected,
            onClick: () => setVideoCollection(collection),
          },
          {
            label: "YouTube playlist",
            onClick: () => setYoutubeOpen(true),
          },
        ]}
      />

      <ImportDialog
        showTrigger={false}
        open={collectionOpen}
        onOpenChange={setCollectionOpen}
        setImportFrom={setImportFrom}
        importFrom={importFrom}
        setKeepUserData={setKeepUserData}
        keepUserData={keepUserData}
        doImport={doImport}
        isValidImportFrom={isValidImportFrom}
        source={source}
        repoCollections={repoCollections}
      />
      <ImportJsonDialog
        isOpen={jsonOpen}
        onOpenChange={setJsonOpen}
        onImport={onJsonImport}
        isConnected={isConnected}
      />
      {videoCollection && (
        <YouTubeVideoImportDialog
          collection={videoCollection}
          requestReply={requestReply}
          onAdd={(track) => onAddVideo(track, videoCollection)}
          onClose={() => setVideoCollection(undefined)}
        />
      )}
      <YouTubePlaylistImportDialog
        showTrigger={false}
        open={youtubeOpen}
        onOpenChange={setYoutubeOpen}
        requestReply={requestReply}
        onImport={onYouTubeImport}
      />
    </>
  );
}
