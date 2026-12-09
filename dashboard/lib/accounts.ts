import 'server-only';

import { randomUUID } from 'node:crypto';

import { isUniqueViolation, query } from './db';
import { ApiError } from './http';
import {
  getDummyPasswordHash,
  hashPassword,
  verifyPassword,
} from './password';

export type Account = {
  id: string;
  email: string;
};

export async function createAccount(
  email: string,
  password: string,
): Promise<Account> {
  const account: Account = { id: randomUUID(), email };
  const passwordHash = await hashPassword(password);

  try {
    await query(
      `
      INSERT INTO dashboard_accounts (id, email, password_hash)
      VALUES ($1, $2, $3)
      `,
      [account.id, account.email, passwordHash],
    );
  } catch (error) {
    if (isUniqueViolation(error)) {
      throw new ApiError(409, 'Email already registered');
    }
    throw error;
  }

  return account;
}

export async function authenticate(
  email: string,
  password: string,
): Promise<Account | null> {
  const { rows } = await query<{
    id: string;
    email: string;
    password_hash: string;
  }>(
    `
    SELECT id, email, password_hash
    FROM dashboard_accounts
    WHERE email = $1
    `,
    [email],
  );

  const account = rows[0];
  if (!account) {
    // Equalize the expensive path for unknown accounts.
    await verifyPassword(password, await getDummyPasswordHash());
    return null;
  }

  const valid = await verifyPassword(password, account.password_hash);
  if (!valid) return null;

  return { id: account.id, email: account.email };
}
