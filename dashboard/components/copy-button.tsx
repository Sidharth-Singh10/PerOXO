"use client";

import { useEffect, useRef, useState } from "react";
import { Check, Copy } from "./icons";
import { copyText } from "./copy";

type CopyStatus = "idle" | "copied" | "failed";

type CopyButtonProps = {
  value: string;
  label: string;
  compact?: boolean;
  tone?: "default" | "on-accent" | "on-dark";
  className?: string;
};

export function CopyButton({
  value,
  label,
  compact = false,
  tone = "default",
  className = "",
}: CopyButtonProps) {
  const [status, setStatus] = useState<CopyStatus>("idle");
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);

  useEffect(() => {
    return () => {
      if (timer.current !== null) {
        clearTimeout(timer.current);
      }
    };
  }, []);

  async function handleCopy() {
    const copied = await copyText(value);
    setStatus(copied ? "copied" : "failed");

    if (timer.current !== null) {
      clearTimeout(timer.current);
    }
    timer.current = setTimeout(() => setStatus("idle"), 2600);
  }

  const accessibleLabel =
    status === "copied" ? `${label} — copied` : status === "failed" ? `${label} — copy failed` : label;

  return (
    <button
      type="button"
      className={[
        "copy-btn",
        compact ? "copy-btn--compact" : "",
        tone === "on-accent" ? "copy-btn--accent" : "",
        tone === "on-dark" ? "copy-btn--dark" : "",
        className,
      ]
        .filter(Boolean)
        .join(" ")}
      onClick={handleCopy}
      aria-label={accessibleLabel}
    >
      {status === "copied" ? <Check size={compact ? 15 : 14} /> : <Copy size={compact ? 15 : 14} />}
      {!compact && (
        <span aria-hidden="true">
          {status === "copied" ? "Copied" : status === "failed" ? "Try again" : "Copy"}
        </span>
      )}
      <span className="sr-only" aria-live="polite">
        {status === "copied" ? "Copied to clipboard." : status === "failed" ? "Copy failed." : ""}
      </span>
    </button>
  );
}
