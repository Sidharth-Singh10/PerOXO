import 'server-only';

import { createHash } from 'node:crypto';

import type { NextRequest } from 'next/server';

import { query } from './db';
import { ApiError } from './http';

export type RateLimitRule = {
  bucket: string;
  limit: number;
  windowSeconds: number;
};

export function rateLimitBucket(kind: string, value: string): string {
  return `${kind}:${createHash('sha256').update(value, 'utf8').digest('hex')}`;
}

/**
 * Prefers the proxy-provided client address. This is only a coarse secondary
 * control: the account and global buckets still apply if a header is spoofed.
 * Deploy behind a trusted proxy that overwrites X-Forwarded-For.
 */
export function clientIp(request: NextRequest): string {
  const forwarded = request.headers.get('x-forwarded-for');
  const firstForwarded = forwarded?.split(',')[0]?.trim();
  const realIp = request.headers.get('x-real-ip')?.trim();
  return (firstForwarded || realIp || 'unknown').slice(0, 128);
}

let nextCleanupAt = 0;

async function maybeCleanup(): Promise<void> {
  const now = Date.now();
  if (now < nextCleanupAt) return;
  nextCleanupAt = now + 60_000;

  try {
    await query(
      "DELETE FROM dashboard_auth_attempts WHERE window_start < now() - interval '1 day'",
    );
  } catch {
    // Cleanup is best-effort; the fixed-window checks below still work.
  }
}

export async function enforceRateLimit(rules: RateLimitRule[]): Promise<void> {
  if (rules.length === 0) return;

  await maybeCleanup();

  const results = await Promise.all(
    rules.map(async (rule) => {
      const { rows } = await query<{ count: number }>(
        `
        INSERT INTO dashboard_auth_attempts AS attempts (bucket, window_start, count)
        VALUES (
          $1,
          to_timestamp(
            floor(extract(epoch FROM clock_timestamp()) / $2::double precision)
            * $2::double precision
          ),
          1
        )
        ON CONFLICT (bucket, window_start) DO UPDATE
        SET count = attempts.count + 1
        RETURNING count
        `,
        [rule.bucket, rule.windowSeconds],
      );

      return { limit: rule.limit, count: rows[0]?.count ?? 1 };
    }),
  );

  if (results.some((result) => result.count > result.limit)) {
    throw new ApiError(429, 'Too many attempts. Try again later.');
  }
}
