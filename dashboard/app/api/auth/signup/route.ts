import type { NextRequest } from 'next/server';

import { createAccount } from '../../../../lib/accounts';
import {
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

    // Counters are read before scrypt runs.
    await enforceRateLimit([
      {
        bucket: rateLimitBucket('signup:ip', clientIp(request)),
        limit: 10,
        windowSeconds: 3600,
      },
      { bucket: 'signup:global', limit: 500, windowSeconds: 3600 },
    ]);

    const account = await createAccount(email, password);
    const token = await createSession(account);

    const response = json({ email: account.email }, 201);
    setSessionCookie(response, token);
    return response;
  });
}

export const GET = () => methodNotAllowed('POST');
export const PUT = () => methodNotAllowed('POST');
export const PATCH = () => methodNotAllowed('POST');
export const DELETE = () => methodNotAllowed('POST');
export const OPTIONS = () => methodNotAllowed('POST');
