import type { NextRequest } from 'next/server';

import {
  assertSameOrigin,
  handleRoute,
  json,
  methodNotAllowed,
  noContent,
  readJsonBody,
} from '../../../../../lib/http';
import { issueProjectKey, revokeProjectKey } from '../../../../../lib/projects';
import { getSessionAccount } from '../../../../../lib/session';
import { requireKeyAction, requireProjectId } from '../../../../../lib/validate';

export const runtime = 'nodejs';
export const dynamic = 'force-dynamic';

type RouteContext = {
  params: Promise<{ projectId: string }>;
};

export async function POST(request: NextRequest, context: RouteContext) {
  return handleRoute(async () => {
    assertSameOrigin(request);

    const session = await getSessionAccount(request);
    const body = await readJsonBody(request, 1024);
    const action = requireKeyAction(body.action);

    const { projectId: rawProjectId } = await context.params;
    const projectId = requireProjectId(rawProjectId);

    const secretApiKey = await issueProjectKey(
      session.accountId,
      projectId,
      action,
    );

    // The plaintext key is returned exactly once, by this successful response.
    return json({ secretApiKey }, 200);
  });
}

export async function DELETE(request: NextRequest, context: RouteContext) {
  return handleRoute(async () => {
    assertSameOrigin(request);

    const session = await getSessionAccount(request);
    const { projectId: rawProjectId } = await context.params;
    const projectId = requireProjectId(rawProjectId);

    await revokeProjectKey(session.accountId, projectId);

    return noContent();
  });
}

export const GET = () => methodNotAllowed('POST, DELETE');
export const PUT = () => methodNotAllowed('POST, DELETE');
export const PATCH = () => methodNotAllowed('POST, DELETE');
export const OPTIONS = () => methodNotAllowed('POST, DELETE');
export const HEAD = () => methodNotAllowed('POST, DELETE');
