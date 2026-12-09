import 'server-only';

import {
  Pool,
  type PoolClient,
  type QueryResult,
  type QueryResultRow,
} from 'pg';

import { getConfig } from './config';

const globalForDb = globalThis as typeof globalThis & {
  __peroxoDashboardPool?: Pool;
};

export function getPool(): Pool {
  if (!globalForDb.__peroxoDashboardPool) {
    const pool = new Pool({
      connectionString: getConfig().databaseUrl,
      application_name: 'peroxo-dashboard',
      max: 5,
      idleTimeoutMillis: 30_000,
      connectionTimeoutMillis: 5_000,
      allowExitOnIdle: false,
    });

    // Never log PostgreSQL error messages here: constraint details can contain
    // account email addresses. The error name is enough for operations.
    pool.on('error', (error) => {
      console.error('[dashboard] postgres idle client error', error.name);
    });

    globalForDb.__peroxoDashboardPool = pool;
  }

  return globalForDb.__peroxoDashboardPool;
}

export function query<T extends QueryResultRow = QueryResultRow>(
  text: string,
  values: unknown[] = [],
): Promise<QueryResult<T>> {
  return getPool().query<T>(text, values);
}

/**
 * Runs a transaction on one checked-out client and always releases it. The
 * short local timeouts bound lock waits and accidental long-running statements.
 */
export async function withTransaction<T>(
  work: (client: PoolClient) => Promise<T>,
): Promise<T> {
  const client = await getPool().connect();

  try {
    await client.query('BEGIN');
    await client.query("SET LOCAL statement_timeout = '10s'");
    await client.query("SET LOCAL lock_timeout = '3s'");
    const result = await work(client);
    await client.query('COMMIT');
    return result;
  } catch (error) {
    try {
      await client.query('ROLLBACK');
    } catch {
      // The connection may already be unusable; release() still returns it.
    }
    throw error;
  } finally {
    client.release();
  }
}

export function isPgErrorCode(error: unknown, code: string): boolean {
  return (
    typeof error === 'object' &&
    error !== null &&
    'code' in error &&
    (error as { code?: unknown }).code === code
  );
}

export function isUniqueViolation(error: unknown): boolean {
  return isPgErrorCode(error, '23505');
}
