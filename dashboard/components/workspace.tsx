"use client";

import { useCallback, useEffect, useRef, useState } from "react";
import {
  ApiError,
  createProject as createProjectRequest,
  errorMessage,
  getProjects,
  isUnauthorized,
  issueKey as issueKeyRequest,
  revokeKey as revokeKeyRequest,
  signOut as signOutRequest,
  type Project,
  type ProjectsPayload,
} from "./api";
import { Masthead } from "./masthead";
import { AuthScreen } from "./auth-screen";
import { Dashboard } from "./dashboard";
import { StatusScreen } from "./status-screen";

type Status = "loading" | "auth" | "ready" | "error";

export function Workspace() {
  const [status, setStatus] = useState<Status>("loading");
  const [data, setData] = useState<ProjectsPayload | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [signOutPending, setSignOutPending] = useState(false);
  const [signOutError, setSignOutError] = useState<string | null>(null);
  const started = useRef(false);

  const expireSession = useCallback(() => {
    setData(null);
    setSignOutError(null);
    setNotice("Your session expired. Sign in to continue.");
    setStatus("auth");
  }, []);

  const load = useCallback(async () => {
    setStatus("loading");
    setLoadError(null);

    try {
      const payload = await getProjects();
      setData(payload);
      setNotice(null);
      setStatus("ready");
    } catch (error) {
      if (isUnauthorized(error)) {
        setData(null);
        setNotice(null);
        setStatus("auth");
      } else {
        setData(null);
        setLoadError(errorMessage(error));
        setStatus("error");
      }
    }
  }, []);

  useEffect(() => {
    if (started.current) return;
    started.current = true;
    void load();
  }, [load]);

  const handleSignedIn = useCallback(async () => {
    try {
      const payload = await getProjects();
      setData(payload);
      setNotice(null);
      setStatus("ready");
    } catch (error) {
      if (isUnauthorized(error)) {
        throw new ApiError("Your session didn't start. Try signing in again.", 401);
      }
      setData(null);
      setLoadError(errorMessage(error));
      setStatus("error");
    }
  }, []);

  const refreshSilently = useCallback(async () => {
    try {
      const payload = await getProjects();
      setData(payload);
    } catch (error) {
      if (isUnauthorized(error)) {
        expireSession();
      }
    }
  }, [expireSession]);

  const handleCreateProject = useCallback(
    async (name: string): Promise<Project> => {
      try {
        const project = await createProjectRequest(name);
        setData((current) =>
          current
            ? {
                ...current,
                projects: [...current.projects, project],
              }
            : current,
        );
        return project;
      } catch (error) {
        if (isUnauthorized(error)) {
          expireSession();
        }
        throw error;
      }
    },
    [expireSession],
  );

  const handleIssueKey = useCallback(
    async (projectId: string, action: "create" | "rotate"): Promise<string> => {
      try {
        const secret = await issueKeyRequest(projectId, action);
        const now = new Date().toISOString();

        setData((current) =>
          current
            ? {
                ...current,
                projects: current.projects.map((project) =>
                  project.id === projectId
                    ? { ...project, hasKey: true, keyUpdatedAt: now }
                    : project,
                ),
              }
            : current,
        );

        void refreshSilently();
        return secret;
      } catch (error) {
        if (isUnauthorized(error)) {
          expireSession();
        }
        throw error;
      }
    },
    [expireSession, refreshSilently],
  );

  const handleRevokeKey = useCallback(
    async (projectId: string): Promise<void> => {
      try {
        await revokeKeyRequest(projectId);

        setData((current) =>
          current
            ? {
                ...current,
                projects: current.projects.map((project) =>
                  project.id === projectId
                    ? { ...project, hasKey: false, keyUpdatedAt: null }
                    : project,
                ),
              }
            : current,
        );

        void refreshSilently();
      } catch (error) {
        if (isUnauthorized(error)) {
          expireSession();
        }
        throw error;
      }
    },
    [expireSession, refreshSilently],
  );

  async function handleSignOut() {
    if (signOutPending) return;

    setSignOutPending(true);
    setSignOutError(null);

    try {
      await signOutRequest();
      setData(null);
      setNotice(null);
      setStatus("auth");
    } catch (error) {
      if (isUnauthorized(error)) {
        setData(null);
        setNotice(null);
        setStatus("auth");
      } else {
        setSignOutError(errorMessage(error));
      }
    } finally {
      setSignOutPending(false);
    }
  }

  return (
    <>
      <Masthead
        email={status === "ready" ? data?.email ?? null : null}
        onSignOut={status === "ready" ? handleSignOut : undefined}
        signOutPending={signOutPending}
        error={signOutError}
        onDismissError={() => setSignOutError(null)}
      />

      {status === "loading" && <StatusScreen kind="loading" />}

      {status === "error" && (
        <StatusScreen
          kind="error"
          message={loadError ?? "The workspace could not be loaded."}
          onRetry={() => void load()}
        />
      )}

      {status === "auth" && <AuthScreen notice={notice} onSignedIn={handleSignedIn} />}

      {status === "ready" && data && (
        <Dashboard
          email={data.email}
          projects={data.projects}
          onCreateProject={handleCreateProject}
          onIssueKey={handleIssueKey}
          onRevokeKey={handleRevokeKey}
        />
      )}
    </>
  );
}
