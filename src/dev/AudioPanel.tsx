import {
  Audio,
  type AudioDeviceInfo,
  type AudioDeviceList,
  type AudioMeterSnapshot,
} from "furifuri-native";
import { Text, View, cleanup, signal } from "nsh";

const METER_TRACK_WIDTH = 180;

function formatError(err: unknown): string {
  if (err instanceof Error) return err.message;
  return String(err);
}

function clampMeterWidth(rms: number): number {
  const scaled = Math.min(1, Math.max(0, rms * 3.0));
  return Math.round(scaled * METER_TRACK_WIDTH);
}

function deviceLabel(dev: AudioDeviceInfo): string {
  const rate = dev.sampleRateHz ? `${Math.round(dev.sampleRateHz / 1000)}k` : "?";
  const ch = dev.channels ? `${dev.channels}ch` : "?";
  return `${dev.isDefault ? "[Default] " : ""}${dev.name} (${rate}, ${ch})`;
}

/**
 * Developer verification panel for M0-PR4 local audio capture, playback,
 * pure-Rust `sonora` AEC3, and 20–30 Hz control-plane meters.
 *
 * Keeps Idle zero-capture on mount: no microphone stream is opened until the
 * user explicitly presses "Start Capture".
 */
export function AudioPanel() {
  const devices = signal<AudioDeviceList>({ inputs: [], outputs: [] });
  const selectedInputId = signal<string | null>(null);
  const aecEnabled = signal(true);
  const meter = signal<AudioMeterSnapshot>({
    inRms: 0,
    outRms: 0,
    vadActive: false,
    capturing: false,
    playing: false,
  });
  const statusLine = signal("Idle (0 capture streams)");
  const lastError = signal<string | null>(null);

  const refreshDevices = () => {
    try {
      const list = Audio.listDevices();
      devices.set(list);
      lastError.set(null);
    } catch (err) {
      lastError.set(formatError(err));
    }
  };

  refreshDevices();

  let unsubscribe: (() => void) | null = null;
  let captureStartedByPanel = false;
  try {
    meter.set(Audio.getMeterSnapshot());
    unsubscribe = Audio.subscribeMeters((snapshot) => {
      meter.set(snapshot);
    });
  } catch (err) {
    lastError.set(formatError(err));
  }

  cleanup(() => {
    unsubscribe?.();
    unsubscribe = null;
    if (captureStartedByPanel) {
      captureStartedByPanel = false;
      try {
        Audio.stopCapture();
      } catch {
        // Ignore teardown errors when native engine is already stopped.
      }
    }
  });

  const handleStartCapture = () => {
    try {
      const report = Audio.startCapture({
        deviceId: selectedInputId(),
        aecEnabled: aecEnabled(),
        noiseSuppression: true,
        agc2Enabled: true,
      });
      captureStartedByPanel = true;
      lastError.set(null);
      statusLine.set(
        `Capturing ${report.deviceName} (${Math.round(report.nativeSampleRateHz)} Hz, ${report.nativeChannels}ch) · opened in ${report.openMs.toFixed(1)} ms`,
      );
    } catch (err) {
      lastError.set(formatError(err));
    }
  };

  const handleStopCapture = () => {
    try {
      const report = Audio.stopCapture();
      captureStartedByPanel = false;
      lastError.set(null);
      statusLine.set(`Capture stopped · released in ${report.closeMs.toFixed(1)} ms`);
    } catch (err) {
      lastError.set(formatError(err));
    }
  };

  const handlePlayTone = () => {
    try {
      Audio.playTestTone({
        freqHz: 440,
        durationMs: 1500,
        sampleRateHz: 24000,
        amplitude: 0.15,
      });
      lastError.set(null);
      statusLine.set("Playing 440 Hz test tone (24 kHz -> native output)");
    } catch (err) {
      lastError.set(formatError(err));
    }
  };

  const handleInterruptPlayback = () => {
    try {
      const report = Audio.interruptPlayback();
      lastError.set(null);
      statusLine.set(
        `Playback interrupted · cleared ${Math.round(report.discardedSamples)} samples in ${report.clearMs.toFixed(3)} ms`,
      );
    } catch (err) {
      lastError.set(formatError(err));
    }
  };

  const cycleInputDevice = () => {
    const inputs = devices().inputs;
    if (inputs.length === 0) {
      selectedInputId.set(null);
      return;
    }
    const current = selectedInputId();
    if (current === null) {
      selectedInputId.set(inputs[0].id);
      return;
    }
    const idx = inputs.findIndex((d) => d.id === current);
    if (idx < 0 || idx + 1 >= inputs.length) {
      selectedInputId.set(null);
    } else {
      selectedInputId.set(inputs[idx + 1].id);
    }
  };

  const activeInputSummary = () => {
    const currentId = selectedInputId();
    if (currentId === null) {
      const def = devices().inputs.find((d) => d.isDefault);
      return def ? `System Default (${def.name})` : "System Default (none)";
    }
    const matched = devices().inputs.find((d) => d.id === currentId);
    return matched ? deviceLabel(matched) : currentId;
  };

  const defaultOutputSummary = () => {
    const def = devices().outputs.find((d) => d.isDefault) ?? devices().outputs[0];
    return def ? deviceLabel(def) : "None";
  };

  return (
    <View testID="dev-audio-panel" class="p-3 rounded-lg border border-border gap-2.5">
      <View class="flex-row items-center justify-between">
        <View class="gap-0.5">
          <Text class="text-foreground font-medium text-sm">Audio Diagnostics (M0-PR4)</Text>
          <Text class="text-muted-foreground text-xs">{statusLine()}</Text>
        </View>
        <View class="flex-row gap-1.5">
          <View
            testID="audio-badge-capture"
            class={
              meter().capturing
                ? "px-2 py-0.5 rounded bg-emerald-600"
                : "px-2 py-0.5 rounded bg-secondary"
            }
          >
            <Text class="text-xs text-white">{meter().capturing ? "MIC ON" : "IDLE"}</Text>
          </View>
          <View
            testID="audio-badge-vad"
            class={
              meter().vadActive
                ? "px-2 py-0.5 rounded bg-amber-600"
                : "px-2 py-0.5 rounded bg-secondary"
            }
          >
            <Text class="text-xs text-white">{meter().vadActive ? "VAD" : "SILENT"}</Text>
          </View>
          <View
            testID="audio-badge-play"
            class={
              meter().playing
                ? "px-2 py-0.5 rounded bg-blue-600"
                : "px-2 py-0.5 rounded bg-secondary"
            }
          >
            <Text class="text-xs text-white">{meter().playing ? "PLAYING" : "QUIET"}</Text>
          </View>
        </View>
      </View>

      <View class="gap-1">
        <Text class="text-muted-foreground text-xs">
          {`Devices: ${devices().inputs.length} in / ${devices().outputs.length} out · Output: ${defaultOutputSummary()}`}
        </Text>
        <Text class="text-muted-foreground text-xs">
          {`Selected Input: ${activeInputSummary()}`}
        </Text>
      </View>

      <View class="flex-row flex-wrap gap-2">
        <View
          testID="audio-refresh-devices"
          class="px-2.5 py-1 rounded bg-secondary"
          onPress={refreshDevices}
        >
          <Text class="text-secondary-foreground text-xs">Refresh Devices</Text>
        </View>
        <View
          testID="audio-cycle-input"
          class="px-2.5 py-1 rounded bg-secondary"
          onPress={cycleInputDevice}
        >
          <Text class="text-secondary-foreground text-xs">Switch Input Mic</Text>
        </View>
        <View
          testID="audio-toggle-aec"
          class="px-2.5 py-1 rounded bg-secondary"
          onPress={() => aecEnabled.set(!aecEnabled())}
        >
          <Text class="text-secondary-foreground text-xs">
            {aecEnabled() ? "AEC3: ON" : "AEC3: OFF"}
          </Text>
        </View>
      </View>

      <View class="flex-row flex-wrap gap-2">
        <View
          testID="audio-start-capture"
          class="px-3 py-1.5 rounded bg-emerald-600"
          onPress={handleStartCapture}
        >
          <Text class="text-white text-xs font-medium">Start Capture</Text>
        </View>
        <View
          testID="audio-stop-capture"
          class="px-3 py-1.5 rounded bg-secondary"
          onPress={handleStopCapture}
        >
          <Text class="text-secondary-foreground text-xs font-medium">Stop Capture</Text>
        </View>
        <View
          testID="audio-play-tone"
          class="px-3 py-1.5 rounded bg-blue-600"
          onPress={handlePlayTone}
        >
          <Text class="text-white text-xs font-medium">Play Test Tone</Text>
        </View>
        <View
          testID="audio-interrupt-playback"
          class="px-3 py-1.5 rounded bg-destructive"
          onPress={handleInterruptPlayback}
        >
          <Text class="text-white text-xs font-medium">Interrupt Playback</Text>
        </View>
      </View>

      <View class="gap-1.5">
        <View class="flex-row items-center gap-2">
          <Text class="text-muted-foreground text-xs w-14">In RMS</Text>
          <View
            class="h-2.5 rounded bg-secondary overflow-hidden"
            style={{ width: METER_TRACK_WIDTH }}
          >
            <View
              testID="audio-in-meter-bar"
              class="h-2.5 bg-emerald-500"
              style={{ width: clampMeterWidth(meter().inRms) }}
            />
          </View>
          <Text class="text-muted-foreground text-xs">{meter().inRms.toFixed(3)}</Text>
        </View>
        <View class="flex-row items-center gap-2">
          <Text class="text-muted-foreground text-xs w-14">Out RMS</Text>
          <View
            class="h-2.5 rounded bg-secondary overflow-hidden"
            style={{ width: METER_TRACK_WIDTH }}
          >
            <View
              testID="audio-out-meter-bar"
              class="h-2.5 bg-blue-500"
              style={{ width: clampMeterWidth(meter().outRms) }}
            />
          </View>
          <Text class="text-muted-foreground text-xs">{meter().outRms.toFixed(3)}</Text>
        </View>
      </View>

      {lastError() ? (
        <Text testID="audio-error-text" class="text-destructive text-xs">
          {`Error: ${lastError()}`}
        </Text>
      ) : null}
    </View>
  );
}
