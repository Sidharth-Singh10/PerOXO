"use client";

import { useEffect, useMemo, useState, type FormEvent } from "react";
import type { KeyAction, Project } from "./api";
import { errorMessage, isUnauthorized } from "./api";
import { formatDate, padCount } from "./format";
import { ProjectCard } from "./project-card";
import { IntegrationCard } from "./integration-card";
import { ConfirmDialog } from "./confirm-dialog";
import { Alert, ArrowUpRight, ProjectStack, Spinner } from "./icons";

type DashboardProps = {
  email: string;
  projects: Project[];
  onCreateProject: (name: string) => Promise<Project>;
  onIssueKey: (projectId: string, action: "create" | "rotate") => Promise<string>;
  onRevokeKey: (projectId: string) => Promise<void>;
};

type PendingConfirm = {
  action: KeyAction;
  projectId: string;
};

function confirmCopy(action: KeyAction, projectName: string) {
  if (action === "create") {
    return {
      title: "Issue an API key?",
      description: `A new secret will be created for “${projectName}”. You will see it once, in this browser session, and it cannot be retrieved later.`,
      confirmLabel: "Create key",
      tone: "primary" as const,
    };
  }

  if (action === "rotate") {
    return {
      title: "Rotate this key?",
      description: `The current key for “${projectName}” stops working as soon as the new one is issued. Update every server that uses it.`,
      confirmLabel: "Rotate key",
      tone: "primary" as const,
    };
  }

  return {
    title: "Revoke this key?",
    description: `The key for “${projectName}” is deleted immediately. This cannot be undone.`,
    confirmLabel: "Revoke key",
    tone: "danger" as const,
  };
}

export function Dashboard({
  email,
  projects,
  onCreateProject,
  onIssueKey,
  onRevokeKey,
}: DashboardProps) {
  const [selectedId, setSelectedId] = useState<string | null>(projects[0]?.id ?? null);
  const [secret, setSecret] = useState<{ projectId: string; value: string } | null>(null);
  const [name, setName] = useState("");
  const [creating, setCreating] = useState(false);
  const [createError, setCreateError] = useState<string | null>(null);
  const [keyError, setKeyError] = useState<string | null>(null);
  const [keyNotice, setKeyNotice] = useState<string | null>(null);
  const [confirm, setConfirm] = useState<PendingConfirm | null>(null);
  const [confirmPending, setConfirmPending] = useState(false);
  const [confirmError, setConfirmError] = useState<string | null>(null);

  const selected = useMemo(
    () => projects.find((project) => project.id === selectedId) ?? null,
    [projects, selectedId],
  );

  const activeKeyCount = useMemo(
    () => projects.filter((project) => project.hasKey).length,
    [projects],
  );

  useEffect(() => {
    if (selectedId && projects.some((project) => project.id === selectedId)) {
      return;
    }
    setSelectedId(projects[0]?.id ?? null);
  }, [projects, selectedId]);

  useEffect(() => {
    setSecret((current) => (current && current.projectId === selectedId ? current : null));
  }, [selectedId]);

  function selectProject(projectId: string) {
    setSelectedId(projectId);
    setKeyError(null);
    setKeyNotice(null);
  }

  async function handleCreateProject(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (creating) return;

    const trimmed = name.trim();

    if (!trimmed) {
      setCreateError("Give the project a name.");
      return;
    }

    if (trimmed.length > 80) {
      setCreateError("Keep the name to 80 characters or fewer.");
      return;
    }

    setCreating(true);
    setCreateError(null);

    try {
      const project = await onCreateProject(trimmed);
      setName("");
      setSelectedId(project.id);
      setKeyError(null);
      setKeyNotice(null);
      setSecret(null);
    } catch (error) {
      if (!isUnauthorized(error)) {
        setCreateError(errorMessage(error));
      }
    } finally {
      setCreating(false);
    }
  }

  function requestAction(action: KeyAction) {
    if (!selected) return;

    setConfirm({ action, projectId: selected.id });
    setConfirmError(null);
  }

  async function handleConfirm() {
    const pending = confirm;
    if (!pending || confirmPending) return;

    setConfirmPending(true);
    setConfirmError(null);

    try {
      if (pending.action === "revoke") {
        await onRevokeKey(pending.projectId);
        setSecret(null);
        setKeyError(null);
        setKeyNotice("Key revoked. Issue a new one whenever your server is ready.");
      } else {
        const value = await onIssueKey(pending.projectId, pending.action);
        setSecret({ projectId: pending.projectId, value });
        setKeyError(null);
        setKeyNotice(null);
      }

      setConfirm(null);
    } catch (error) {
      if (!isUnauthorized(error)) {
        setConfirmError(errorMessage(error));
      }
    } finally {
      setConfirmPending(false);
    }
  }

  function closeConfirm() {
    if (confirmPending) return;
    setConfirm(null);
    setConfirmError(null);
  }

  const confirmProject = confirm
    ? projects.find((project) => project.id === confirm.projectId) ?? null
    : null;

  const dialog = confirm
    ? confirmCopy(confirm.action, confirmProject?.name ?? "this project")
    : null;

  const selectedSecret = secret && secret.projectId === selected?.id ? secret.value : null;

  return (
    <main id="main" className="dash-main">
      <section className="dash-hero reveal" aria-labelledby="dash-title">
        <div className="dash-heading">
          <span className="eyebrow">
            <span className="eyebrow-dot" aria-hidden="true" />
            {projects.length === 1 ? "1 project" : `${projects.length} projects`} · live
          </span>
          <h1 id="dash-title" className="dash-title">
            Projects &amp;
            <br />
            <em>API keys.</em>
          </h1>
          <p className="dash-lede">
            Create a project, issue a server key, and keep the handshake clean. Secrets are shown once
            and never written to this browser.
          </p>
        </div>

        <aside className="hero-rail" aria-label="Workspace summary">
          <div className="rail-item">
            <span className="rail-label">Projects</span>
            <span className="rail-value">{padCount(projects.length)}</span>
          </div>
          <div className="rail-item">
            <span className="rail-label">Active keys</span>
            <span className="rail-value">{padCount(activeKeyCount)}</span>
          </div>
          <div className="rail-item">
            <span className="rail-label">Dashboard session</span>
            <span className="rail-value rail-value-small">JWT · cookie</span>
          </div>
          <div className="rail-item rail-item-email">
            <span className="rail-label">Signed in as</span>
            <span className="rail-value rail-value-small" title={email}>
              {email}
            </span>
          </div>
        </aside>
      </section>

      <div className="dash-grid">
        <section className="col-projects reveal d2" aria-labelledby="projects-heading">
          <div className="bezel">
            <div className="bezel-core panel">
              <div className="panel-head">
                <div>
                  <span className="panel-kicker">Directory</span>
                  <h2 id="projects-heading" className="panel-title">
                    Projects
                  </h2>
                </div>
                <span className="count-chip" aria-label={`${projects.length} projects`}>
                  {padCount(projects.length)}
                </span>
              </div>

              <form className="create-form" onSubmit={handleCreateProject} noValidate>
                <label className="sr-only" htmlFor="project-name">
                  New project name
                </label>
                <input
                  id="project-name"
                  name="projectName"
                  className="create-input"
                  type="text"
                  placeholder="Name a new project"
                  value={name}
                  onChange={(event) => {
                    setName(event.target.value);
                    if (createError) setCreateError(null);
                  }}
                  maxLength={80}
                  autoComplete="off"
                  enterKeyHint="done"
                  disabled={creating}
                  aria-invalid={Boolean(createError)}
                  aria-describedby={createError ? "create-error" : undefined}
                />
                <button
                  type="submit"
                  className="create-submit"
                  disabled={creating}
                  aria-label={creating ? "Creating project" : "Create project"}
                >
                  {creating ? <Spinner /> : <ArrowUpRight size={17} />}
                </button>
              </form>

              {createError && (
                <p className="field-error create-error" id="create-error" role="alert">
                  {createError}
                </p>
              )}

              {projects.length === 0 ? (
                <div className="empty-state">
                  <span className="empty-mark" aria-hidden="true">
                    <ProjectStack size={21} />
                  </span>
                  <h3 className="empty-title">A clean slate.</h3>
                  <p className="empty-text">
                    No projects yet. Name one above to create its container, then issue a key when your
                    server is ready.
                  </p>
                </div>
              ) : (
                <ul className="project-list">
                  {projects.map((project, index) => {
                    const isSelected = project.id === selectedId;

                    return (
                      <li key={project.id}>
                        <button
                          type="button"
                          className="project-row"
                          aria-current={isSelected ? "true" : undefined}
                          onClick={() => selectProject(project.id)}
                        >
                          <span className="project-index" aria-hidden="true">
                            {padCount(index + 1)}
                          </span>
                          <span className="project-main">
                            <span className="project-name">{project.name}</span>
                            <span className="project-meta">
                              Created {formatDate(project.createdAt)}
                            </span>
                          </span>
                          <span className={`key-pill ${project.hasKey ? "" : "is-empty"}`}>
                            <span className="dot" aria-hidden="true" />
                            {project.hasKey ? "Key active" : "No key"}
                          </span>
                          <span className="row-arrow" aria-hidden="true">
                            <ArrowUpRight size={14} />
                          </span>
                        </button>
                      </li>
                    );
                  })}
                </ul>
              )}
            </div>
          </div>
        </section>

        <aside className="col-detail reveal d3" aria-label="Project details and integration">
          {selected ? (
            <ProjectCard
              key={selected.id}
              project={selected}
              secret={selectedSecret}
              onDismissSecret={() => setSecret(null)}
              onRequestAction={requestAction}
              error={keyError}
              notice={keyNotice}
            />
          ) : (
            <div className="bezel">
              <div className="bezel-core detail-card detail-empty">
                <span className="panel-kicker">Selected project</span>
                <h2 className="detail-title">
                  {projects.length > 0 ? "Choose a project." : "Nothing selected."}
                </h2>
                <p className="detail-copy">
                  {projects.length > 0
                    ? "Pick a project from the directory to see its ID, key state, and connection details."
                    : "Create a project to hold an API key and reveal its connection details here."}
                </p>
                <ol className="step-list">
                  <li>
                    <span className="step-index">01</span>
                    <span>Name a project</span>
                  </li>
                  <li>
                    <span className="step-index">02</span>
                    <span>Issue a server key</span>
                  </li>
                  <li>
                    <span className="step-index">03</span>
                    <span>Connect your server</span>
                  </li>
                </ol>
              </div>
            </div>
          )}

          <IntegrationCard project={selected} />
        </aside>
      </div>

      <div className="site-foot">
        <span>PerOXO — quiet infrastructure for conversation.</span>
        <span>Secrets live in memory only.</span>
      </div>

      <ConfirmDialog
        open={Boolean(confirm && dialog)}
        title={dialog?.title ?? ""}
        description={dialog?.description ?? ""}
        confirmLabel={dialog?.confirmLabel ?? "Confirm"}
        tone={dialog?.tone ?? "primary"}
        pending={confirmPending}
        error={confirmError}
        onConfirm={() => void handleConfirm()}
        onClose={closeConfirm}
      />
    </main>
  );
}
