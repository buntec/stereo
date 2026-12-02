import { ProgressBar } from "@astryxdesign/core/ProgressBar";
import { HStack, StackItem } from "@astryxdesign/core/Stack";
import { Text } from "@astryxdesign/core/Text";
import { Tooltip } from "@astryxdesign/core/Tooltip";
import { useAudioCacheUsage } from "./AudioCache.ts";

const formatGb = (bytes: number) =>
  (bytes / 1e9).toLocaleString(undefined, { maximumFractionDigits: 1 });

/**
 * How full the audio download cache is. Once full, the least recently played
 * tracks are evicted to make room. Hidden without audio downloads.
 */
function AudioCacheMeter({ isCompact = false }: { isCompact?: boolean }) {
  const usage = useAudioCacheUsage();
  if (!usage || usage.limitBytes <= 0) return null;
  const percent = Math.min(
    100,
    Math.round((usage.usedBytes / usage.limitBytes) * 100),
  );
  return (
    <Tooltip
      content={`Audio cache: ${formatGb(usage.usedBytes)} of ${formatGb(usage.limitBytes)} GB used. The least recently played tracks make room for new ones.`}
    >
      <HStack vAlign="center" gap={1} className="audio-cache-meter">
        <StackItem className="audio-cache-meter-bar">
          <ProgressBar
            label="Audio cache"
            isLabelHidden
            value={percent}
            variant={percent >= 95 ? "warning" : "neutral"}
          />
        </StackItem>
        {!isCompact && (
          <Text type="supporting" color="secondary">
            {percent}%
          </Text>
        )}
      </HStack>
    </Tooltip>
  );
}

export default AudioCacheMeter;
