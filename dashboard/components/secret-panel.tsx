"use client";

import { useEffect, useId, useRef } from "react";
import { CopyButton } from "./copy-button";
import { Key } from "./icons";

type SecretPanelProps = {
  value: string;
  projectName: string;
  onDismiss: () => void;
};

export function SecretPanel({ value, projectName, onDismiss }: SecretPanelProps) {
  const headingRef = useRef<HTMLHeadingElement>(null);
  const headingId = useId();

  useEffect(() => {
    headingRef.current?.focus();
  }, []);

  return (
    <section className="secret-panel" aria-labelledby={headingId}>
      <div className="secret-top">
        <span className="secret-kicker">
          <Key size={14} />
          Shown once
        </span>
        <button type="button" className="secret-dismiss" onClick={onDismiss}>
          Hide secret
        </button>
      </div>

      <h3 ref={headingRef} id={headingId} className="secret-title" tabIndex={-1}>
        New key for {projectName}
      </h3>
      <p className="secret-copy">
        Copy this secret into your server environment now. It is kept in this page&rsquo;s memory only and
        will not be shown again.
      </p>

      <div className="secret-value-row">
        <code className="secret-value" aria-label="New API key">
          {value}
        </code>
        <CopyButton value={value} label="Copy API key" tone="on-accent" className="secret-copy-btn" />
      </div>
    </section>
  );
}
