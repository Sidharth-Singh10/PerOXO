"use client";

import { Alert, ArrowUpRight, BrandMark, Refresh } from "./icons";

type StatusScreenProps =
  | { kind: "loading" }
  | { kind: "error"; message: string; onRetry: () => void };

export function StatusScreen(props: StatusScreenProps) {
  if (props.kind === "loading") {
    return (
      <main id="main" className="status-main">
        <div className="bezel status-bezel reveal">
          <div className="bezel-core status-card" aria-busy="true" aria-live="polite">
            <span className="status-mark" aria-hidden="true">
              <BrandMark className="status-brand" />
            </span>
            <span className="panel-kicker">Opening console</span>
            <h1 className="status-title">Fetching your workspace.</h1>
            <p className="status-copy">Checking your session and loading projects.</p>
            <div className="loading-track" aria-hidden="true">
              <span />
            </div>
          </div>
        </div>
      </main>
    );
  }

  return (
    <main id="main" className="status-main">
      <div className="bezel status-bezel reveal">
        <div className="bezel-core status-card">
          <span className="status-mark is-error" aria-hidden="true">
            <Alert size={21} />
          </span>
          <span className="panel-kicker">Connection interrupted</span>
          <h1 className="status-title">We couldn&rsquo;t open the console.</h1>
          <p className="status-copy" role="alert">
            {props.message}
          </p>
          <button type="button" className="btn btn-primary status-retry" onClick={props.onRetry}>
            <Refresh size={16} />
            <span>Try again</span>
            <span className="btn-icon-nest" aria-hidden="true">
              <ArrowUpRight size={14} />
            </span>
          </button>
          <p className="micro-note status-note">
            If this keeps happening, the dashboard server may be unreachable.
          </p>
        </div>
      </div>
    </main>
  );
}
