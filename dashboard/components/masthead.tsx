"use client";

import { Alert, BrandMark, LogOut, Spinner, Sun, X } from "./icons";

type MastheadProps = {
  email?: string | null;
  onSignOut?: () => void;
  signOutPending?: boolean;
  error?: string | null;
  onDismissError?: () => void;
};

export function Masthead({
  email,
  onSignOut,
  signOutPending = false,
  error = null,
  onDismissError,
}: MastheadProps) {
  return (
    <header className="masthead">
      <div className="masthead-shell">
        <div className="brand" aria-label="PerOXO Console">
          <BrandMark className="brand-mark" />
          <span className="brand-word">
            Per<span className="brand-oxo">OXO</span>
          </span>
          <span className="brand-sub">Console</span>
        </div>

        {email && onSignOut ? (
          <div className="masthead-user">
            <span className="masthead-email" title={email}>
              {email}
            </span>
            <button
              type="button"
              className="signout-btn"
              onClick={onSignOut}
              disabled={signOutPending}
              aria-label="Sign out"
            >
              {signOutPending ? <Spinner /> : <LogOut size={16} />}
              <span className="signout-label">Sign out</span>
            </button>
          </div>
        ) : (
          <span className="masthead-mode">
            <Sun size={14} />
            Light
          </span>
        )}
      </div>

      {error && (
        <div className="masthead-error" role="alert">
          <Alert size={15} />
          <span>{error}</span>
          {onDismissError && (
            <button type="button" onClick={onDismissError} aria-label="Dismiss sign-out error">
              <X size={14} />
            </button>
          )}
        </div>
      )}
    </header>
  );
}
