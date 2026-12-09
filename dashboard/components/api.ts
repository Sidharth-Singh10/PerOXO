export type Project = {
  id: string;
  name: string;
  createdAt: string;
  hasKey: boolean;
  keyUpdatedAt: string | null;
};

export type ProjectsPayload = {
  email: string;
  projects: Project[];
};

export type KeyAction = "create" | "rotate" | "revoke";

export class ApiError extends Error {
  readonly status: number;
  readonly hasServerMessage: boolean;

  constructor(message: string, status: number, hasServerMessage = false) {
    super(message);
    this.name = "ApiError";
    this.status = status;
    this.hasServerMessage = hasServerMessage;
  }
}

function defaultMessage(status: number): string {
  if (status === 0) {
    return "We couldn't reach the server. Check your connection and try again.";
  }
  if (status === 401) {
    return "Your session is no longer valid. Sign in again.";
  }
  if (status === 403) {
    return "You don't have access to that resource.";
  }
  if (status === 404) {
    return "That resource no longer exists.";
  }
  if (status === 409) {
    return "That conflicts with something that already exists.";
  }
  if (status === 429) {
    return "Too many attempts. Wait a moment and try again.";
  }
  if (status >= 500) {
    return "The server had a problem. Try again in a moment.";
  }
  return "The request didn't go through. Try again.";
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

async function request<T>(path: string, init?: RequestInit): Promise<T> {
  let response: Response;

  try {
    response = await fetch(path, {
      ...init,
      credentials: "same-origin",
      cache: "no-store",
      headers: {
        Accept: "application/json",
        ...(init?.body ? { "Content-Type": "application/json" } : {}),
        ...init?.headers,
      },
    });
  } catch {
    throw new ApiError(defaultMessage(0), 0);
  }

  const text = await response.text();
  let payload: unknown = null;

  if (text) {
    try {
      payload = JSON.parse(text);
    } catch {
      payload = null;
    }
  }

  if (!response.ok) {
    const serverMessage =
      isRecord(payload) && typeof payload.error === "string" && payload.error.trim().length > 0
        ? payload.error.trim()
        : null;

    throw new ApiError(serverMessage ?? defaultMessage(response.status), response.status, Boolean(serverMessage));
  }

  if (response.status === 204) {
    return undefined as T;
  }

  return payload as T;
}

function expectProject(payload: unknown): Project {
  if (isRecord(payload) && isRecord(payload.project)) {
    return payload.project as Project;
  }
  throw new ApiError("The server returned an unexpected response. Try again.", 0);
}

function expectProjects(payload: unknown): ProjectsPayload {
  if (isRecord(payload) && Array.isArray(payload.projects) && typeof payload.email === "string") {
    return {
      email: payload.email,
      projects: payload.projects as Project[],
    };
  }
  throw new ApiError("The server returned an unexpected response. Try again.", 0);
}

function expectSecret(payload: unknown): string {
  if (
    isRecord(payload) &&
    typeof payload.secretApiKey === "string" &&
    payload.secretApiKey.length > 0
  ) {
    return payload.secretApiKey;
  }
  throw new ApiError("The server did not return a usable key. Try again.", 0);
}

export async function signIn(email: string, password: string): Promise<void> {
  await request<unknown>("/api/auth/login", {
    method: "POST",
    body: JSON.stringify({ email, password }),
  });
}

export async function signUp(email: string, password: string): Promise<void> {
  await request<unknown>("/api/auth/signup", {
    method: "POST",
    body: JSON.stringify({ email, password }),
  });
}

export async function signOut(): Promise<void> {
  await request<unknown>("/api/auth/logout", {
    method: "POST",
    body: JSON.stringify({}),
  });
}

export async function getProjects(): Promise<ProjectsPayload> {
  return expectProjects(await request<unknown>("/api/projects"));
}

export async function createProject(name: string): Promise<Project> {
  return expectProject(
    await request<unknown>("/api/projects", {
      method: "POST",
      body: JSON.stringify({ name }),
    }),
  );
}

export async function issueKey(projectId: string, action: "create" | "rotate"): Promise<string> {
  return expectSecret(
    await request<unknown>(`/api/projects/${encodeURIComponent(projectId)}/key`, {
      method: "POST",
      body: JSON.stringify({ action }),
    }),
  );
}

export async function revokeKey(projectId: string): Promise<void> {
  await request<unknown>(`/api/projects/${encodeURIComponent(projectId)}/key`, {
    method: "DELETE",
  });
}

export function isUnauthorized(error: unknown): boolean {
  return error instanceof ApiError && error.status === 401;
}

export function errorMessage(error: unknown): string {
  if (error instanceof ApiError) {
    return error.message;
  }
  if (error instanceof Error && error.message) {
    return error.message;
  }
  return "Something went wrong. Try again.";
}
