import { JuneMark } from "./AccountGate";
import { Spinner } from "../ui/Spinner";

export function AccountLoadingScreen() {
  return (
    <div className="welcome-screen welcome-screen-loading">
      <div
        className="welcome-loading-card"
        role="status"
        aria-label="Starting Company OS"
        aria-live="polite"
      >
        <span className="welcome-mark welcome-loading-mark" aria-hidden>
          <span className="welcome-mark-symbol">
            <JuneMark />
          </span>
        </span>
        <Spinner className="welcome-loading-spinner" size="md" aria-hidden />
        <p>Starting Company OS…</p>
      </div>
    </div>
  );
}
