import { ProgressBar } from "@astryxdesign/core/ProgressBar";
import { HStack, StackItem } from "@astryxdesign/core/Stack";
import { Text } from "@astryxdesign/core/Text";
import { Tooltip } from "@astryxdesign/core/Tooltip";
import { useAudioCacheUsage } from "./AudioCache.ts";

/** A size in GB, or MB below a tenth of a GB, which would round to 0 GB. */
const formatSize = (bytes: number) => {
  const [value, unit] = bytes < 1e8 ? [bytes / 1e6, "MB"] : [bytes / 1e9, "GB"];
  return `${value.toLocaleString(undefined, { maximumFractionDigits: 1 })} ${unit}`;
};

/**
 * How full the audio download cache is. Once full, the least recently played
 * tracks are evicted to make room. Hidden without audio downloads.
 */
function AudioCacheMeter() {
  const usage = useAudioCacheUsage();
  if (!usage || usage.limitBytes <= 0) return null;
  const percent = Math.min(
    100,
    Math.round((usage.usedBytes / usage.limitBytes) * 100),
  );
  const used = `${formatSize(usage.usedBytes)} of ${formatSize(usage.limitBytes)} used`;
  return (
    <Tooltip
      placement="below"
      content={`Audio cache: ${used}. The least recently played tracks make room for new ones.`}
    >
      {/* Focusable, so that keyboard users get the tooltip too. */}
      <HStack
        vAlign="center"
        gap={1}
        className="audio-cache-meter"
        tabIndex={0}
      >
        <StackItem className="audio-cache-meter-bar">
          <ProgressBar
            label={`Audio cache, ${used}`}
            isLabelHidden
            value={percent}
            // A full cache is normal: it makes room by evicting. Only one
            // over its limit, held there by the track it keeps, is unusual.
            variant={usage.usedBytes > usage.limitBytes ? "warning" : "neutral"}
          />
        </StackItem>
        <Text type="supporting" color="secondary">
          {percent}%
        </Text>
      </HStack>
    </Tooltip>
  );
}

export default AudioCacheMeter;
