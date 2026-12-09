import type { NextRequest } from 'next/server';

import {
  assertSameOrigin,
  handleRoute,
  methodNotAllowed,
  noContent,
  readJsonBody,
} from '../../../../lib/http';
import {
  clearSessionCookie,
  revokeSession,
  SESSION_COOKIE_NAME,
  verifySessionToken,
} from '../../../../lib/session';

export const runtime = 'nodejs';
export const dynamic = 'force-dynamic';

export async function POST(request: NextRequest) {
  return handleRoute(async () => {
    assertSameOrigin(request);
    await readJsonBody(request, 512);

    const token = request.cookies.get(SESSION_COOKIE_NAME)?.value;
    if (token) {
      const session = await verifySessionToken(token);
      if (session) {
        await revokeSession(session.jti, session.accountId);
      }
    }

    // Idempotent: an absent or already-invalid session still clears the cookie.
    const response = noContent();
    clearSessionCookie(response);
    return response;
  });
}

export const GET = () => methodNotAllowed('POST');
export const PUT = () => methodNotAllowed('POST');
export const PATCH = () => methodNotAllowed('POST');
export const DELETE = () => methodNotAllowed('POST');
export const OPTIONS = () => methodNotAllowed('POST');
