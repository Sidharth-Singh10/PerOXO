import type { NextRequest } from 'next/server';

import { authenticate } from '../../../../lib/accounts';
import {
  ApiError,
  assertSameOrigin,
  handleRoute,
  json,
  methodNotAllowed,
  readJsonBody,
} from '../../../../lib/http';
import {
  clientIp,
  enforceRateLimit,
  rateLimitBucket,
} from '../../../../lib/rate-limit';
import { createSession, setSessionCookie } from '../../../../lib/session';
import { requireEmail, requirePassword } from '../../../../lib/validate';

export const runtime = 'nodejs';
export const dynamic = 'force-dynamic';

export async function POST(request: NextRequest) {
  return handleRoute(async () => {
    assertSameOrigin(request);

    const body = await readJsonBody(request, 4096);
    const email = requireEmail(body.email);
    const password = requirePassword(body.password);

    // Counters are read before the account lookup and scrypt verification.
    await enforceRateLimit([
      {
        bucket: rateLimitBucket('login:email', email),
        limit: 10,
        windowSeconds: 900,
      },
      {
        bucket: rateLimitBucket('login:ip', clientIp(request)),
        limit: 30,
        windowSeconds: 900,
      },
      { bucket: 'login:global', limit: 2_000, windowSeconds: 300 },
    ]);

    const account = await authenticate(email, password);
    if (!account) {
      throw new ApiError(401, 'Invalid email or password');
    }

    const token = await createSession(account);

    const response = json({ email: account.email }, 200);
    setSessionCookie(response, token);
    return response;
  });
}

export const GET = () => methodNotAllowed('POST');
export const PUT = () => methodNotAllowed('POST');
export const PATCH = () => methodNotAllowed('POST');
export const DELETE = () => methodNotAllowed('POST');
export const OPTIONS = () => methodNotAllowed('POST');
