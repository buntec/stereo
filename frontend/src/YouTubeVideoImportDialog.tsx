import { useRef, useState } from "react";
import { Button } from "@astryxdesign/core/Button";
import { Dialog, DialogHeader } from "@astryxdesign/core/Dialog";
import { Layout, LayoutContent, LayoutFooter } from "@astryxdesign/core/Layout";
import { HStack } from "@astryxdesign/core/Stack";
import { TextInput } from "@astryxdesign/core/TextInput";
import { EditTrackDialog } from "./EditDialog.tsx";
import type { ITrack, RequestReply, ServerMsg } from "./Types.tsx";

type Props = {
  collection: string;
  requestReply: RequestReply;
  onAdd: (track: ITrack) => void;
  onClose: () => void;
};

// Mounted for one import only. Closing or switching collections discards the
// draft, and callbacks from that mount can't update a reopened dialog.
export default function YouTubeVideoImportDialog({
  collection,
  requestReply,
  onAdd,
  onClose,
}: Props) {
  const [input, setInput] = useState("");
  const [error, setError] = useState<string>();
  const [loading, setLoading] = useState(false);
  const lookup = useRef(0);
  const [review, setReview] =
    useState<Extract<ServerMsg, { type: "youtube-video-info" }>>();

  const submit = () => {
    if (!input.trim() || loading) return;
    const current = ++lookup.current;
    setLoading(true);
    setError(undefined);
    requestReply(
      { type: "lookup-youtube-video", input: input.trim(), collection },
      (msg) => {
        if (lookup.current !== current) return;
        setLoading(false);
        if (msg.type === "youtube-video-info" && "track" in msg) {
          setReview(msg);
        } else {
          setError(
            msg.type === "error-reply" && "message" in msg
              ? msg.message
              : "Stereo couldn't look up the video. Please try again.",
          );
        }
      },
      60_000,
    );
  };

  if (review) {
    return (
      <EditTrackDialog
        isOpen
        onOpenChange={onClose}
        sourceVideo={review}
        value={review.track}
        isValid={!!review.track.title.trim()}
        // A manual fixup holds the setter for the draft it searched with.
        // Discard the result if the user has edited that draft in the meantime.
        setValue={(track) =>
          setReview((current) =>
            current === review ? { ...review, track } : current,
          )
        }
        resetValue={onClose}
        commit={() => onAdd(review.track)}
        requestReply={requestReply}
      />
    );
  }

  return (
    <Dialog isOpen onOpenChange={onClose} purpose="form">
      <Layout
        header={
          <DialogHeader title="Import YouTube video" onOpenChange={onClose} />
        }
        content={
          <LayoutContent>
            <TextInput
              label="Video URL or ID"
              description="YouTube or YouTube Music"
              value={input}
              onChange={(value) => {
                lookup.current++;
                setInput(value);
                setLoading(false);
                setError(undefined);
              }}
              status={error ? { type: "error", message: error } : undefined}
              onKeyDown={(event) => {
                if (event.key === "Enter" && !event.nativeEvent.isComposing)
                  submit();
              }}
            />
          </LayoutContent>
        }
        footer={
          <LayoutFooter>
            <HStack gap={2} hAlign="end">
              <Button label="Cancel" variant="secondary" onClick={onClose} />
              <Button
                label="Look up video"
                variant="primary"
                isLoading={loading}
                isDisabled={!input.trim()}
                onClick={submit}
              />
            </HStack>
          </LayoutFooter>
        }
      />
    </Dialog>
  );
}
