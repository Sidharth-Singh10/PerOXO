import 'server-only';

export const JWT_ISSUER = 'peroxo-dashboard';
export const JWT_AUDIENCE = 'peroxo-dashboard-web';

export type DashboardConfig = {
  databaseUrl: string;
  origin: string;
  jwtSecret: Uint8Array;
  jwtIssuer: string;
  jwtAudience: string;
};

let cached: DashboardConfig | undefined;

export class ConfigurationError extends Error {
  constructor(message: string) {
    super(message);
    this.name = 'ConfigurationError';
  }
}

function fail(message: string): never {
  throw new ConfigurationError(message);
}

function isLocalDevHost(hostname: string): boolean {
  return (
    process.env.NODE_ENV !== 'production' &&
    (hostname === 'localhost' ||
      hostname === '127.0.0.1' ||
      hostname === '[::1]' ||
      hostname === '::1')
  );
}

/**
 * Loads and validates server-only configuration lazily so that importing a
 * route module during `next build` does not require production secrets.
 */
export function getConfig(): DashboardConfig {
  if (cached) return cached;

  const databaseUrl = process.env.DASHBOARD_DATABASE_URL?.trim();
  if (!databaseUrl) {
    fail('DASHBOARD_DATABASE_URL is required');
  }
  if (!/^postgres(?:ql)?:\/\//i.test(databaseUrl)) {
    fail('DASHBOARD_DATABASE_URL must be a postgres:// or postgresql:// URL');
  }
  if (/\s/.test(databaseUrl)) {
    fail('DASHBOARD_DATABASE_URL must not contain whitespace');
  }

  const rawOrigin = process.env.DASHBOARD_ORIGIN?.trim();
  if (!rawOrigin) {
    fail('DASHBOARD_ORIGIN is required');
  }

  let originUrl: URL;
  try {
    originUrl = new URL(rawOrigin);
  } catch {
    fail('DASHBOARD_ORIGIN must be an absolute URL');
  }

  if (originUrl.username || originUrl.password) {
    fail('DASHBOARD_ORIGIN must not contain credentials');
  }
  if (originUrl.search || originUrl.hash || originUrl.pathname !== '/') {
    fail('DASHBOARD_ORIGIN must be an origin with no path, query, or fragment');
  }
  if (originUrl.protocol !== 'https:' && !isLocalDevHost(originUrl.hostname)) {
    fail('DASHBOARD_ORIGIN must use https (http is allowed only for local development)');
  }

  const rawSecret = process.env.DASHBOARD_JWT_SECRET ?? '';
  const jwtSecret = Buffer.from(rawSecret, 'utf8');
  if (jwtSecret.length < 32) {
    fail('DASHBOARD_JWT_SECRET must be at least 32 bytes');
  }
  if (/^(change|replace|example|secret|password|test|development)/i.test(rawSecret)) {
    fail('DASHBOARD_JWT_SECRET must be an explicit random value, not a placeholder');
  }

  cached = {
    databaseUrl,
    // URL.origin normalizes case and default ports, giving one canonical value
    // to compare against the browser's Origin header.
    origin: originUrl.origin,
    jwtSecret,
    jwtIssuer: JWT_ISSUER,
    jwtAudience: JWT_AUDIENCE,
  };
  return cached;
}
