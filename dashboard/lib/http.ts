import 'server-only';

import { NextResponse, type NextRequest } from 'next/server';

import { ConfigurationError, getConfig } from './config';

const SECURITY_HEADERS: Record<string, string> = {
  'Cache-Control': 'no-store, max-age=0, must-revalidate',
  Pragma: 'no-cache',
  Expires: '0',
  'X-Content-Type-Options': 'nosniff',
  'X-Frame-Options': 'DENY',
  'Referrer-Policy': 'no-referrer',
  'Content-Security-Policy': "default-src 'none'; frame-ancestors 'none'; base-uri 'none'",
};

export class ApiError extends Error {
  readonly status: number;

  constructor(status: number, message: string) {
    super(message);
    this.name = 'ApiError';
    this.status = status;
  }
}

export function json(data: unknown, status = 200): NextResponse {
  return NextResponse.json(data, { status, headers: SECURITY_HEADERS });
}

export function noContent(): NextResponse {
  return new NextResponse(null, { status: 204, headers: SECURITY_HEADERS });
}

export function methodNotAllowed(allow: string): NextResponse {
  const response = json({ error: 'Method not allowed' }, 405);
  response.headers.set('Allow', allow);
  return response;
}

export async function handleRoute(
  work: () => Promise<NextResponse>,
): Promise<NextResponse> {
  try {
    return await work();
  } catch (error) {
    if (error instanceof ApiError) {
      return json({ error: error.message }, error.status);
    }

    if (error instanceof ConfigurationError) {
      // Messages name missing/invalid variables only; they never include values.
      console.error('[dashboard] configuration error:', error.message);
      return json({ error: 'Server is not configured' }, 500);
    }

    const code =
      typeof error === 'object' && error !== null && 'code' in error
        ? String((error as { code?: unknown }).code ?? '')
        : '';
    const name = error instanceof Error ? error.name : 'UnknownError';

    // Never log the error message, request body, SQL, password, or secret.
    console.error('[dashboard] route failed', { name, code: code || undefined });

    if (code === '40001' || code === '55P03') {
      return json({ error: 'Conflict. Please retry.' }, 409);
    }

    return json({ error: 'Internal server error' }, 500);
  }
}

/**
 * Every mutating route is same-origin only. Origin is mandatory (browsers send
 * it on same-origin fetch POSTs), and Sec-Fetch-Site is rejected when it names
 * a cross-site or same-site context.
 */
export function assertSameOrigin(request: NextRequest): void {
  const origin = request.headers.get('origin');
  if (!origin) {
    throw new ApiError(403, 'Forbidden');
  }

  let parsed: URL;
  try {
    parsed = new URL(origin);
  } catch {
    throw new ApiError(403, 'Forbidden');
  }

  if (
    parsed.username ||
    parsed.password ||
    parsed.pathname !== '/' ||
    parsed.search ||
    parsed.hash ||
    parsed.origin !== getConfig().origin
  ) {
    throw new ApiError(403, 'Forbidden');
  }

  const fetchSite = request.headers.get('sec-fetch-site');
  if (fetchSite !== null && fetchSite !== 'same-origin') {
    throw new ApiError(403, 'Forbidden');
  }
}

export function assertJsonContentType(request: NextRequest): void {
  const contentType = request.headers.get('content-type');
  const mediaType = contentType?.split(';', 1)[0]?.trim().toLowerCase();
  if (mediaType !== 'application/json') {
    throw new ApiError(415, 'Content-Type must be application/json');
  }
}

/**
 * Reads a JSON object with a hard cap on the actual number of bytes received,
 * not just the declared Content-Length.
 */
export async function readJsonBody(
  request: NextRequest,
  maxBytes: number,
): Promise<Record<string, unknown>> {
  assertJsonContentType(request);

  const contentLength = request.headers.get('content-length');
  if (contentLength !== null) {
    if (!/^\d+$/.test(contentLength)) {
      throw new ApiError(400, 'Invalid request');
    }
    if (Number(contentLength) > maxBytes) {
      throw new ApiError(413, 'Request body too large');
    }
  }

  if (!request.body) {
    throw new ApiError(400, 'Invalid request');
  }

  const reader = request.body.getReader();
  const chunks: Buffer[] = [];
  let total = 0;

  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      if (!value) continue;

      total += value.byteLength;
      if (total > maxBytes) {
        try {
          await reader.cancel();
        } catch {
          // The response is already a 413; a failed cancel does not change it.
        }
        throw new ApiError(413, 'Request body too large');
      }
      chunks.push(Buffer.from(value));
    }
  } catch (error) {
    if (error instanceof ApiError) throw error;
    throw new ApiError(400, 'Invalid request');
  }

  if (total === 0) {
    throw new ApiError(400, 'Invalid request');
  }

  let parsed: unknown;
  try {
    parsed = JSON.parse(Buffer.concat(chunks, total).toString('utf8'));
  } catch {
    throw new ApiError(400, 'Invalid JSON');
  }

  if (parsed === null || typeof parsed !== 'object' || Array.isArray(parsed)) {
    throw new ApiError(400, 'Invalid request');
  }

  return parsed as Record<string, unknown>;
}
