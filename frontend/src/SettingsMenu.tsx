import { Button } from "@astryxdesign/core/Button";
import { Divider } from "@astryxdesign/core/Divider";
import { IconButton } from "@astryxdesign/core/IconButton";
import { Popover } from "@astryxdesign/core/Popover";
import { Slider } from "@astryxdesign/core/Slider";
import { Switch } from "@astryxdesign/core/Switch";
import { VStack } from "@astryxdesign/core/Stack";
import { Text } from "@astryxdesign/core/Text";
import { GearIcon, ResetIcon } from "@radix-ui/react-icons";
import type { ReactNode } from "react";
import { usePrefersReducedMotion } from "./useBeatPulse.ts";
import type {
  AirSettings,
  BackgroundSettings,
  DiscoBallSettings,
} from "./Types.tsx";

/** How strongly the background pulses with the beats by default, in %: not at all. */
export const DEFAULT_BACKGROUND_PULSE = 0;
/** The pulse's earlier default, stored in many installs' settings without being chosen. */
export const LEGACY_BACKGROUND_PULSE = 50;

type SettingsMenuProps = {
  /** Whether the background artwork is shown at all. */
  backgroundShown: boolean;
  setBackgroundShown: (shown: boolean) => void;
  backgroundPulse: number;
  setBackgroundPulse: (pulse: number) => void;
  /** The background artwork's saturation, opacity and blur. */
  background: BackgroundSettings;
  setBackground: (background: BackgroundSettings) => void;
  /** The air the header's speaker stacks push with the beats. */
  air: AirSettings;
  setAir: (air: AirSettings) => void;
  /** The disco ball hanging from the top. */
  discoBall: DiscoBallSettings;
  setDiscoBall: (discoBall: DiscoBallSettings) => void;
  /**
   * Whether any of the visual effects (the disco ball, the background, the
   * speaker air) has a stored setting, even one set back to its default.
   */
  hasVisualOverrides: boolean;
  /**
   * Clears the visual effects' settings, for their defaults; shows the
   * background again if it's hidden. Not the appearance (light or dark).
   */
  resetVisualEffects: () => void;
  /** Controls that live in the nav bar on wide screens (e.g. the appearance switch). */
  header?: ReactNode;
  footer?: ReactNode;
};

// A popover rather than a dialog, so the background stays visible while
// adjusting how it pulses.
function SettingsMenu({
  backgroundShown,
  setBackgroundShown,
  backgroundPulse,
  setBackgroundPulse,
  background,
  setBackground,
  air,
  setAir,
  discoBall,
  setDiscoBall,
  hasVisualOverrides,
  resetVisualEffects,
  header,
  footer,
}: SettingsMenuProps) {
  // The motion settings do nothing for those who prefer reduced motion: the
  // ball stays still and the beats move nothing (DiscoBall.tsx, useBeatPulse.ts,
  // SpeakerStack.tsx). Say so rather than offer them.
  const still = usePrefersReducedMotion();
  const reducedMotion = "Your system asks for reduced motion";
  const airSlider = (
    key: Exclude<keyof AirSettings, "isOn">,
    label: string,
    tooltip: string,
    min: number,
    max: number,
    step: number,
    formatValue: (v: number) => string,
  ) => (
    <Slider
      label={label}
      labelTooltip={tooltip}
      value={air[key]}
      onChange={(v: number) => setAir({ ...air, [key]: v })}
      min={min}
      max={max}
      step={step}
      formatValue={formatValue}
      valueDisplay="text"
      isDisabled={!air.isOn || still}
      disabledMessage={still ? reducedMotion : "Speaker air is off"}
    />
  );
  const backgroundSlider = (
    key: keyof BackgroundSettings,
    label: string,
    tooltip: string,
    max: number,
    formatValue: (v: number) => string,
  ) => (
    <Slider
      label={label}
      labelTooltip={tooltip}
      value={background[key]}
      onChange={(v: number) => setBackground({ ...background, [key]: v })}
      min={0}
      max={max}
      step={5}
      formatValue={formatValue}
      valueDisplay="text"
      isDisabled={!backgroundShown}
      disabledMessage="Background is off"
    />
  );
  const percent = (v: number) => `${v}%`;
  const ms = (v: number) => `${v} ms`;
  const px = (v: number) => (v === 0 ? "Off" : v.toFixed(1));

  return (
    <Popover
      label="Settings"
      placement="below"
      alignment="end"
      width={280}
      content={
        <VStack gap={3}>
          <Text type="label" weight="bold">
            Settings
          </Text>
          {header}
          <Switch
            label="Background artwork"
            labelTooltip="Whether the playing track's artwork fills the background. Shortcut: B."
            value={backgroundShown}
            onChange={setBackgroundShown}
            labelPosition="start"
            labelSpacing="spread"
          />
          <Slider
            label="Background pulse"
            labelTooltip="How strongly the background pulses with the beats."
            value={backgroundPulse}
            onChange={(v: number) => setBackgroundPulse(v)}
            min={0}
            max={100}
            step={5}
            formatValue={(v) => (v === 0 ? "Off" : `${v}%`)}
            valueDisplay="text"
            isDisabled={!backgroundShown || still}
            disabledMessage={still ? reducedMotion : "Background is off"}
          />
          {backgroundSlider(
            "saturation",
            "Background saturation",
            "How colourful the background is; 0% is greyscale.",
            200,
            percent,
          )}
          {backgroundSlider(
            "opacity",
            "Background opacity",
            "How strongly the background shows between beats.",
            100,
            percent,
          )}
          {backgroundSlider(
            "blur",
            "Background blur",
            "How strongly the background is blurred.",
            200,
            (v) => (v === 0 ? "Off" : `${v}%`),
          )}
          <Divider />
          <Switch
            label="Disco ball"
            labelTooltip="Whether a disco ball hangs from the top of the window."
            value={discoBall.isShown}
            onChange={(isShown) => setDiscoBall({ ...discoBall, isShown })}
            labelPosition="start"
            labelSpacing="spread"
          />
          <Slider
            label="Rotation speed"
            labelTooltip="How fast the disco ball turns, in revolutions per minute."
            value={discoBall.speed}
            onChange={(speed: number) => setDiscoBall({ ...discoBall, speed })}
            min={0}
            max={30}
            step={1}
            formatValue={(v) => (v === 0 ? "Still" : `${v} rpm`)}
            valueDisplay="text"
            isDisabled={!discoBall.isShown || still}
            disabledMessage={still ? reducedMotion : "Disco ball is hidden"}
          />
          <Slider
            label="Ball size"
            labelTooltip="The disco ball's diameter, as a share of the window's shorter side."
            value={discoBall.size}
            onChange={(size: number) => setDiscoBall({ ...discoBall, size })}
            min={10}
            max={100}
            step={5}
            formatValue={percent}
            valueDisplay="text"
            isDisabled={!discoBall.isShown}
            disabledMessage="Disco ball is hidden"
          />
          <Slider
            label="Cord length"
            labelTooltip="How far below the top of the window the disco ball hangs (less where the window is too short for it)."
            value={discoBall.cord}
            onChange={(cord: number) => setDiscoBall({ ...discoBall, cord })}
            min={0}
            max={400}
            step={4}
            formatValue={(v) => `${v} px`}
            valueDisplay="text"
            isDisabled={!discoBall.isShown}
            disabledMessage="Disco ball is hidden"
          />
          <Divider />
          <Switch
            label="Speaker air"
            labelTooltip="Whether the speaker stacks in the header push air out with the beats."
            value={air.isOn}
            onChange={(isOn) => setAir({ ...air, isOn })}
            isDisabled={still}
            disabledMessage={reducedMotion}
            labelPosition="start"
            labelSpacing="spread"
          />
          {airSlider(
            "waveDuration",
            "Wave duration",
            "How long each beat's pressure wave travels before it fades.",
            200,
            1500,
            50,
            ms,
          )}
          {airSlider(
            "waveTravel",
            "Wave travel",
            "How far each wave travels from the speakers, in cabinet widths.",
            0.2,
            3,
            0.1,
            (v) => `${v.toFixed(1)}×`,
          )}
          {airSlider(
            "calmTurbulence",
            "Calm turbulence",
            "How much the air wobbles the waves between beats.",
            0,
            10,
            0.5,
            px,
          )}
          {airSlider(
            "beatTurbulence",
            "Beat turbulence",
            "How much the air wobbles the waves on a full beat.",
            0,
            20,
            0.5,
            px,
          )}
          {airSlider(
            "settleTime",
            "Settle time",
            "How quickly the air calms down after a beat.",
            50,
            600,
            10,
            ms,
          )}
          <Divider />
          <Button
            label="Reset visual effects"
            icon={<ResetIcon />}
            variant="ghost"
            size="sm"
            isDisabled={!hasVisualOverrides}
            onClick={resetVisualEffects}
          />
          {backgroundShown ? null : (
            <Text type="supporting">
              Resetting also shows the background artwork again.
            </Text>
          )}
          {footer}
        </VStack>
      }
    >
      <IconButton
        label="Settings"
        tooltip="Settings"
        icon={<GearIcon />}
        variant="ghost"
        className="settings-button"
      />
    </Popover>
  );
}

export default SettingsMenu;
