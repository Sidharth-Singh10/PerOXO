import type { NextRequest } from 'next/server';

import {
  assertSameOrigin,
  handleRoute,
  json,
  methodNotAllowed,
  readJsonBody,
} from '../../../lib/http';
import { createProject, listProjects } from '../../../lib/projects';
import { getSessionAccount } from '../../../lib/session';
import { requireProjectName } from '../../../lib/validate';

export const runtime = 'nodejs';
export const dynamic = 'force-dynamic';

export async function GET(request: NextRequest) {
  return handleRoute(async () => {
    const session = await getSessionAccount(request);
    const projects = await listProjects(session.accountId);
    return json({ email: session.email, projects });
  });
}

export async function POST(request: NextRequest) {
  return handleRoute(async () => {
    assertSameOrigin(request);

    const session = await getSessionAccount(request);
    const body = await readJsonBody(request, 2048);
    const name = requireProjectName(body.name);

    const project = await createProject(session.accountId, name);
    return json({ project }, 201);
  });
}

export const PUT = () => methodNotAllowed('GET, POST');
export const PATCH = () => methodNotAllowed('GET, POST');
export const DELETE = () => methodNotAllowed('GET, POST');
export const OPTIONS = () => methodNotAllowed('GET, POST');
