"use client";

import { useEffect, useRef } from "react";
import type { KeyAction, Project } from "./api";
import { formatDate } from "./format";
import { CopyButton } from "./copy-button";
import { SecretPanel } from "./secret-panel";
import { Alert, ArrowUpRight, Key, Refresh, Trash } from "./icons";

type ProjectCardProps = {
  project: Project;
  secret: string | null;
  onDismissSecret: () => void;
  onRequestAction: (action: KeyAction) => void;
  error: string | null;
  notice: string | null;
};

export function ProjectCard({
  project,
  secret,
  onDismissSecret,
  onRequestAction,
  error,
  notice,
}: ProjectCardProps) {
  const keyHeadingRef = useRef<HTMLHeadingElement>(null);
  const previousHadKey = useRef(project.hasKey);

  useEffect(() => {
    if (previousHadKey.current && !project.hasKey) {
      const frame = requestAnimationFrame(() => keyHeadingRef.current?.focus());
      previousHadKey.current = project.hasKey;
      return () => cancelAnimationFrame(frame);
    }
    previousHadKey.current = project.hasKey;
  }, [project.hasKey]);

  return (
    <div className="bezel">
      <div className="bezel-core detail-card">
        <div className="detail-top">
          <span className="panel-kicker">Selected project</span>
          <span className={`status-chip ${project.hasKey ? "is-active" : "is-empty"}`}>
            <span className="dot" aria-hidden="true" />
            {project.hasKey ? "Key active" : "No key"}
          </span>
        </div>

        <h2 className="detail-title">{project.name}</h2>

        <div className="id-row">
          <span className="id-label">Project ID</span>
          <code className="id-value">{project.id}</code>
          <CopyButton value={project.id} label="Copy project ID" compact />
        </div>

        <dl className="meta-grid">
          <div className="meta-cell">
            <dt className="meta-label">Created</dt>
            <dd className="meta-value">{formatDate(project.createdAt)}</dd>
          </div>
          <div className="meta-cell">
            <dt className="meta-label">Key updated</dt>
            <dd className="meta-value">{formatDate(project.keyUpdatedAt)}</dd>
          </div>
        </dl>

        <section className="key-section" aria-labelledby="key-heading">
          <div className="key-head">
            <h3 ref={keyHeadingRef} id="key-heading" className="key-title" tabIndex={-1}>
              API key
            </h3>
            <span className="key-hint">Server-side</span>
          </div>

          {secret && (
            <SecretPanel value={secret} projectName={project.name} onDismiss={onDismissSecret} />
          )}

          {error && (
            <p className="inline-alert" role="alert">
              <Alert size={15} />
              <span>{error}</span>
            </p>
          )}

          {notice && (
            <p className="inline-note" role="status">
              {notice}
            </p>
          )}

          {project.hasKey ? (
            <>
              <div className="key-mask-row">
                <span className="masked-key" aria-label="The API key is hidden">
                  ••••••••••••••••••••
                </span>
                <span className="key-hint">Not retrievable</span>
              </div>
              <p className="key-copy">
                Issued or rotated {formatDate(project.keyUpdatedAt)}. The full secret is only available
                in the panel above, once. Rotate it if it may have been exposed.
              </p>
              <div className="key-actions">
                <button
                  type="button"
                  className="btn btn-ghost btn-small"
                  onClick={() => onRequestAction("rotate")}
                >
                  <Refresh size={15} />
                  <span>Rotate key</span>
                </button>
                <button
                  type="button"
                  className="btn btn-danger-quiet btn-small"
                  onClick={() => onRequestAction("revoke")}
                >
                  <Trash size={15} />
                  <span>Revoke key</span>
                </button>
              </div>
            </>
          ) : (
            <>
              <p className="key-copy">
                No key has been issued for this project. Create one when your server is ready to
                connect.
              </p>
              <div className="key-actions">
                <button
                  type="button"
                  className="btn btn-primary btn-small"
                  onClick={() => onRequestAction("create")}
                >
                  <Key size={15} />
                  <span>Create API key</span>
                  <span className="btn-icon-nest" aria-hidden="true">
                    <ArrowUpRight size={14} />
                  </span>
                </button>
              </div>
            </>
          )}
        </section>
      </div>
    </div>
  );
}
