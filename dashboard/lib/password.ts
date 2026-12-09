import 'server-only';

import { Buffer } from 'node:buffer';
import { randomBytes, scrypt, timingSafeEqual } from 'node:crypto';

const ALGORITHM = 'scrypt';
const COST = 65_536;
const BLOCK_SIZE = 8;
const PARALLELIZATION = 1;
const KEY_LENGTH = 64;
const SALT_LENGTH = 16;

// Verification accepts only a bounded subset of parameters, so a malformed or
// tampered row cannot turn sign-in into an unbounded memory/CPU operation.
const MIN_COST = 16_384;
const MAX_COST = 65_536;
const MAX_BLOCK_SIZE = 8;
const MAX_PARALLELIZATION = 2;
const MIN_HASH_LENGTH = 32;
const MAX_HASH_LENGTH = 64;
const MIN_SALT_LENGTH = 16;
const MAX_SALT_LENGTH = 32;

export const MAX_PASSWORD_BYTES = 512;

type ScryptParameters = {
  cost: number;
  blockSize: number;
  parallelization: number;
};

function maxMemoryFor(parameters: ScryptParameters): number {
  const required = 128 * parameters.cost * parameters.blockSize * 2;
  return Math.min(128 * 1024 * 1024, Math.max(64 * 1024 * 1024, required));
}

function deriveKey(
  password: string,
  salt: Buffer,
  keyLength: number,
  parameters: ScryptParameters,
): Promise<Buffer> {
  return new Promise((resolve, reject) => {
    scrypt(
      password,
      salt,
      keyLength,
      {
        N: parameters.cost,
        r: parameters.blockSize,
        p: parameters.parallelization,
        maxmem: maxMemoryFor(parameters),
      },
      (error, derivedKey) => {
        if (error) reject(error);
        else resolve(derivedKey);
      },
    );
  });
}

function decodeComponent(value: string): Buffer | null {
  if (!value || value.length > 128 || !/^[A-Za-z0-9_-]+$/.test(value)) {
    return null;
  }
  try {
    const decoded = Buffer.from(value, 'base64url');
    return decoded.length > 0 ? decoded : null;
  } catch {
    return null;
  }
}

function parseStoredHash(stored: string):
  | {
      salt: Buffer;
      hash: Buffer;
      parameters: ScryptParameters;
    }
  | null {
  const parts = stored.split('$');
  if (parts.length !== 6 || parts[0] !== ALGORITHM) return null;

  const cost = Number(parts[1]);
  const blockSize = Number(parts[2]);
  const parallelization = Number(parts[3]);

  if (!Number.isInteger(cost) || (cost & (cost - 1)) !== 0) return null;
  if (cost < MIN_COST || cost > MAX_COST) return null;
  if (
    !Number.isInteger(blockSize) ||
    blockSize < 1 ||
    blockSize > MAX_BLOCK_SIZE
  ) {
    return null;
  }
  if (
    !Number.isInteger(parallelization) ||
    parallelization < 1 ||
    parallelization > MAX_PARALLELIZATION
  ) {
    return null;
  }

  const salt = decodeComponent(parts[4]);
  const hash = decodeComponent(parts[5]);
  if (!salt || !hash) return null;
  if (salt.length < MIN_SALT_LENGTH || salt.length > MAX_SALT_LENGTH) return null;
  if (hash.length < MIN_HASH_LENGTH || hash.length > MAX_HASH_LENGTH) return null;

  return {
    salt,
    hash,
    parameters: { cost, blockSize, parallelization },
  };
}

export async function hashPassword(password: string): Promise<string> {
  if (Buffer.byteLength(password, 'utf8') > MAX_PASSWORD_BYTES) {
    throw new Error('Password exceeds the hashing limit');
  }

  const salt = randomBytes(SALT_LENGTH);
  const parameters: ScryptParameters = {
    cost: COST,
    blockSize: BLOCK_SIZE,
    parallelization: PARALLELIZATION,
  };
  const hash = await deriveKey(password, salt, KEY_LENGTH, parameters);

  return [
    ALGORITHM,
    parameters.cost,
    parameters.blockSize,
    parameters.parallelization,
    salt.toString('base64url'),
    hash.toString('base64url'),
  ].join('$');
}

export async function verifyPassword(
  password: string,
  stored: string,
): Promise<boolean> {
  if (Buffer.byteLength(password, 'utf8') > MAX_PASSWORD_BYTES) {
    return false;
  }

  const parsed = parseStoredHash(stored);
  if (!parsed) return false;

  try {
    const actual = await deriveKey(
      password,
      parsed.salt,
      parsed.hash.length,
      parsed.parameters,
    );
    if (actual.length !== parsed.hash.length) return false;
    return timingSafeEqual(actual, parsed.hash);
  } catch {
    return false;
  }
}

let dummyHash: Promise<string> | undefined;

/**
 * A real hash of a random, discarded value. Login verifies against this when
 * the email does not exist so missing and existing accounts take comparable
 * scrypt time.
 */
export function getDummyPasswordHash(): Promise<string> {
  if (!dummyHash) {
    dummyHash = hashPassword(randomBytes(32).toString('base64url')).catch(
      (error: unknown) => {
        dummyHash = undefined;
        throw error;
      },
    );
  }
  return dummyHash;
}
