import 'server-only';

import { randomUUID } from 'node:crypto';

import { jwtVerify, SignJWT } from 'jose';
import type { NextRequest, NextResponse } from 'next/server';

import { getConfig } from './config';
import { query } from './db';
import { ApiError } from './http';

export const SESSION_COOKIE_NAME = '__Host-peroxo_dashboard_session';
export const SESSION_TTL_SECONDS = 7 * 24 * 60 * 60;

const UUID_PATTERN =
  /^[0-9a-f]{8}-[0-9a-f]{4}-[1-5][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i;

export type AccountSession = {
  accountId: string;
  email: string;
  jti: string;
};

async function mintSessionToken(
  accountId: string,
  jti: string,
  issuedAt: number,
): Promise<string> {
  const config = getConfig();

  return new SignJWT({})
    .setProtectedHeader({ alg: 'HS256', typ: 'JWT' })
    .setSubject(accountId)
    .setJti(jti)
    .setIssuer(config.jwtIssuer)
    .setAudience(config.jwtAudience)
    .setIssuedAt(issuedAt)
    .setExpirationTime(issuedAt + SESSION_TTL_SECONDS)
    .sign(config.jwtSecret);
}

export async function createSession(account: {
  id: string;
  email: string;
}): Promise<string> {
  const jti = randomUUID();
  const issuedAt = Math.floor(Date.now() / 1000);
  const expiresAt = new Date((issuedAt + SESSION_TTL_SECONDS) * 1000);

  const token = await mintSessionToken(account.id, jti, issuedAt);

  // A server-side row makes logout and suspected-token revocation effective
  // immediately, in addition to JWT expiry.
  await query(
    `
    INSERT INTO dashboard_sessions (jti, account_id, expires_at)
    VALUES ($1, $2, $3)
    `,
    [jti, account.id, expiresAt],
  );

  return token;
}

export async function verifySessionToken(
  token: string,
): Promise<AccountSession | null> {
  if (!token || token.length > 4096) return null;

  const config = getConfig();

  let payload: Record<string, unknown>;
  try {
    const verified = await jwtVerify(token, config.jwtSecret, {
      algorithms: ['HS256'],
      issuer: config.jwtIssuer,
      audience: config.jwtAudience,
      clockTolerance: 5,
      requiredClaims: ['sub', 'jti', 'exp', 'iat'],
    });
    payload = verified.payload;
  } catch {
    return null;
  }

  const accountId = payload.sub;
  const jti = payload.jti;

  if (typeof accountId !== 'string' || !UUID_PATTERN.test(accountId)) {
    return null;
  }
  if (typeof jti !== 'string' || !UUID_PATTERN.test(jti)) {
    return null;
  }

  const { rows } = await query<{ id: string; email: string }>(
    `
    SELECT a.id, a.email
    FROM dashboard_sessions s
    JOIN dashboard_accounts a ON a.id = s.account_id
    WHERE s.jti = $1
      AND s.account_id = $2
      AND s.revoked_at IS NULL
      AND s.expires_at > now()
    `,
    [jti, accountId],
  );

  const account = rows[0];
  if (!account) return null;

  return { accountId: account.id, email: account.email, jti };
}

export async function getSessionAccount(
  request: NextRequest,
): Promise<AccountSession> {
  const token = request.cookies.get(SESSION_COOKIE_NAME)?.value;
  if (!token) {
    throw new ApiError(401, 'Not authenticated');
  }

  const session = await verifySessionToken(token);
  if (!session) {
    throw new ApiError(401, 'Not authenticated');
  }

  return session;
}

export function setSessionCookie(response: NextResponse, token: string): void {
  response.cookies.set({
    name: SESSION_COOKIE_NAME,
    value: token,
    httpOnly: true,
    secure: true,
    sameSite: 'strict',
    path: '/',
    maxAge: SESSION_TTL_SECONDS,
  });
}

export function clearSessionCookie(response: NextResponse): void {
  response.cookies.set({
    name: SESSION_COOKIE_NAME,
    value: '',
    httpOnly: true,
    secure: true,
    sameSite: 'strict',
    path: '/',
    maxAge: 0,
    expires: new Date(0),
  });
}

export async function revokeSession(
  jti: string,
  accountId: string,
): Promise<void> {
  await query(
    `
    UPDATE dashboard_sessions
    SET revoked_at = now()
    WHERE jti = $1
      AND account_id = $2
      AND revoked_at IS NULL
    `,
    [jti, accountId],
  );
}
