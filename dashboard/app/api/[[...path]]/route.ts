import { json } from '../../../lib/http';

export const runtime = 'nodejs';
export const dynamic = 'force-dynamic';

const notFound = () => json({ error: 'Not found' }, 404);

export const GET = notFound;
export const POST = notFound;
export const PUT = notFound;
export const PATCH = notFound;
export const DELETE = notFound;
export const HEAD = notFound;
export const OPTIONS = notFound;
