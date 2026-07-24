import { IconAudio } from "central-icons/IconAudio";
import { IconStop } from "central-icons/IconStop";
import { useCallback, useEffect, useRef, useState } from "react";
import { DotSpinner } from "../DotSpinner";
import { messageFromError } from "../../lib/errors";
import {
  DEVICE_ACTION_STATUS_EVENT,
  type DeviceActionUiStatus,
  companyOsDeviceActionCancel,
  companyOsDeviceActionStatus,
} from "../../lib/tauri";

const TERMINAL_PHASES = new Set<DeviceActionUiStatus["phase"]>([
  "completed",
  "cancelled",
  "failed",
]);

/** Always-mounted, presentation-only status for server-approved desktop audio.
 * The native client owns file selection and authority checks; this component
 * can only observe safe state and request cancellation of the current action. */
export function DeviceActionTray() {
  const [status, setStatus] = useState<DeviceActionUiStatus>();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string>();
  const mounted = useRef(true);

  const refresh = useCallback(async () => {
    try {
      const next = await companyOsDeviceActionStatus();
      if (mounted.current) setStatus(next);
    } catch {
      // Startup and shutdown can briefly leave the native bridge unavailable.
    }
  }, []);

  useEffect(() => {
    mounted.current = true;
    void refresh();
    let unlisten: (() => void) | undefined;
    let aborted = false;
    import("@tauri-apps/api/event")
      .then(({ listen }) =>
        listen<DeviceActionUiStatus>(DEVICE_ACTION_STATUS_EVENT, (event) => {
          if (mounted.current) {
            setError(undefined);
            setStatus(event.payload);
          }
        }),
      )
      .then((cleanup) => {
        if (aborted) cleanup();
        else unlisten = cleanup;
      })
      .catch(() => {});
    return () => {
      mounted.current = false;
      aborted = true;
      unlisten?.();
    };
  }, [refresh]);

  useEffect(() => {
    if (!status || !TERMINAL_PHASES.has(status.phase)) return;
    const timeout = window.setTimeout(() => {
      if (mounted.current) setStatus(undefined);
    }, 8_000);
    return () => window.clearTimeout(timeout);
  }, [status]);

  const cancel = useCallback(async () => {
    setBusy(true);
    setError(undefined);
    try {
      const accepted = await companyOsDeviceActionCancel();
      if (!accepted && mounted.current) {
        setError("This desktop audio action is no longer active.");
        void refresh();
      }
    } catch (nextError) {
      if (mounted.current) setError(messageFromError(nextError));
    } finally {
      if (mounted.current) setBusy(false);
    }
  }, [refresh]);

  if (!status || status.phase === "idle") return null;
  const active = !TERMINAL_PHASES.has(status.phase) && status.phase !== "authority_lost";

  return (
    <aside
      className="connector-approvals device-action-tray"
      aria-label="Desktop audio action"
      aria-live="polite"
      role="status"
      data-phase={status.phase}
    >
      <header className="device-action-tray-header">
        <span className="connector-approvals-stack-mark" aria-hidden>
          <IconAudio size={12} />
        </span>
        <strong>Desktop audio</strong>
        {active ? <DotSpinner className="device-action-tray-spinner" /> : null}
      </header>
      <div className="device-action-tray-body">
        <p>{status.message}</p>
        {status.fileName ? <span title={status.fileName}>{status.fileName}</span> : null}
      </div>
      {status.cancellable ? (
        <div className="device-action-tray-actions">
          <button
            type="button"
            className="btn btn-ghost"
            disabled={busy}
            onClick={() => void cancel()}
          >
            <IconStop size={12} aria-hidden />
            Cancel
          </button>
        </div>
      ) : null}
      {error ? (
        <p className="device-action-tray-error" role="alert">
          {error}
        </p>
      ) : null}
    </aside>
  );
}
