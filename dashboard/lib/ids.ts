import 'server-only';

import { randomBytes } from 'node:crypto';

const ID_ALPHABET =
  'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-';
const KEY_ALPHABET =
  'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789';

const PROJECT_ID_RANDOM_LENGTH = 21;
const SECRET_KEY_RANDOM_LENGTH = 40;

function randomCharacters(length: number, alphabet: string): string {
  const acceptanceLimit = 256 - (256 % alphabet.length);
  const characters: string[] = [];

  while (characters.length < length) {
    const bytes = randomBytes(Math.max(length, 16));
    for (const byte of bytes) {
      if (byte >= acceptanceLimit) continue;
      characters.push(alphabet[byte % alphabet.length]);
      if (characters.length === length) break;
    }
  }

  return characters.join('');
}

/**
 * Matches the existing auth-service shape: peroxo_pj_<21 url-safe characters>.
 * This alphabet has 64 symbols, so the byte mapping is unbiased.
 */
export function newProjectId(): string {
  return `peroxo_pj_${randomCharacters(PROJECT_ID_RANDOM_LENGTH, ID_ALPHABET)}`;
}

/**
 * Matches the existing auth-service shape: peroxo_<40 alphanumeric characters>.
 * Rejection sampling avoids modulo bias for the 62-symbol alphabet.
 */
export function newSecretApiKey(): string {
  return `peroxo_${randomCharacters(SECRET_KEY_RANDOM_LENGTH, KEY_ALPHABET)}`;
}
