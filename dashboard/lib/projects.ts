import 'server-only';

import {
  isUniqueViolation,
  query,
  withTransaction,
} from './db';
import { ApiError } from './http';
import { newProjectId, newSecretApiKey } from './ids';

export type ProjectSummary = {
  id: string;
  name: string;
  createdAt: string;
  hasKey: boolean;
  keyUpdatedAt: string | null;
};

type ProjectRow = {
  id: string;
  name: string;
  created_at: Date | string;
  has_key: boolean;
  key_updated_at: Date | string | null;
};

function toIsoString(value: Date | string): string {
  return value instanceof Date ? value.toISOString() : new Date(value).toISOString();
}

function mapProject(row: ProjectRow): ProjectSummary {
  return {
    id: row.id,
    name: row.name,
    createdAt: toIsoString(row.created_at),
    hasKey: row.has_key,
    keyUpdatedAt: row.key_updated_at ? toIsoString(row.key_updated_at) : null,
  };
}

export async function listProjects(
  accountId: string,
): Promise<ProjectSummary[]> {
  const { rows } = await query<ProjectRow>(
    `
    SELECT
      p.id,
      p.name,
      p.created_at,
      (tk.project_id IS NOT NULL) AS has_key,
      CASE
        WHEN tk.project_id IS NULL THEN NULL
        ELSE p.key_updated_at
      END AS key_updated_at
    FROM dashboard_projects p
    LEFT JOIN tenant_keys tk ON tk.project_id = p.id
    WHERE p.account_id = $1
    ORDER BY p.created_at DESC, p.id DESC
    `,
    [accountId],
  );

  return rows.map(mapProject);
}

export async function createProject(
  accountId: string,
  name: string,
): Promise<ProjectSummary> {
  for (let attempt = 0; attempt < 3; attempt += 1) {
    const id = newProjectId();

    try {
      const { rows } = await query<{
        id: string;
        name: string;
        created_at: Date;
      }>(
        `
        INSERT INTO dashboard_projects (id, account_id, name)
        VALUES ($1, $2, $3)
        RETURNING id, name, created_at
        `,
        [id, accountId, name],
      );

      const project = rows[0];
      if (!project) {
        throw new Error('Project insert returned no row');
      }

      return {
        id: project.id,
        name: project.name,
        createdAt: toIsoString(project.created_at),
        hasKey: false,
        keyUpdatedAt: null,
      };
    } catch (error) {
      if (isUniqueViolation(error)) continue;
      throw error;
    }
  }

  throw new Error('Could not allocate a unique project id');
}

/**
 * Locks the dashboard project row first, then checks ownership and mutates the
 * compatible tenant_keys row. Concurrent create/rotate/revoke calls for the same
 * project therefore serialize instead of producing split state.
 */
export async function issueProjectKey(
  accountId: string,
  projectId: string,
  action: 'create' | 'rotate',
): Promise<string> {
  return withTransaction(async (client) => {
    const owned = await client.query<{ id: string }>(
      `
      SELECT id
      FROM dashboard_projects
      WHERE id = $1 AND account_id = $2
      FOR UPDATE
      `,
      [projectId, accountId],
    );

    if (owned.rowCount !== 1) {
      throw new ApiError(404, 'Project not found');
    }

    const secretApiKey = newSecretApiKey();

    if (action === 'create') {
      const inserted = await client.query<{ project_id: string }>(
        `
        INSERT INTO tenant_keys (project_id, secret_api_key)
        VALUES ($1, $2)
        ON CONFLICT (project_id) DO NOTHING
        RETURNING project_id
        `,
        [projectId, secretApiKey],
      );

      if (inserted.rowCount !== 1) {
        throw new ApiError(409, 'Project already has a key');
      }
    } else {
      const updated = await client.query<{ project_id: string }>(
        `
        UPDATE tenant_keys
        SET secret_api_key = $2
        WHERE project_id = $1
        RETURNING project_id
        `,
        [projectId, secretApiKey],
      );

      if (updated.rowCount !== 1) {
        throw new ApiError(409, 'Project does not have a key');
      }
    }

    await client.query(
      `
      UPDATE dashboard_projects
      SET key_updated_at = now()
      WHERE id = $1 AND account_id = $2
      `,
      [projectId, accountId],
    );

    return secretApiKey;
  });
}

/**
 * Idempotent for an owned project: deleting an absent key still succeeds, while
 * the project row and its metadata are preserved.
 */
export async function revokeProjectKey(
  accountId: string,
  projectId: string,
): Promise<void> {
  await withTransaction(async (client) => {
    const owned = await client.query<{ id: string }>(
      `
      SELECT id
      FROM dashboard_projects
      WHERE id = $1 AND account_id = $2
      FOR UPDATE
      `,
      [projectId, accountId],
    );

    if (owned.rowCount !== 1) {
      throw new ApiError(404, 'Project not found');
    }

    // Ownership was checked above under the project row lock. The tenant_keys
    // primary key makes this the exact, single key for that project.
    await client.query('DELETE FROM tenant_keys WHERE project_id = $1', [
      projectId,
    ]);

    await client.query(
      `
      UPDATE dashboard_projects
      SET key_updated_at = NULL
      WHERE id = $1 AND account_id = $2
      `,
      [projectId, accountId],
    );
  });
}
