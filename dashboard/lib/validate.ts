import 'server-only';

import { Buffer } from 'node:buffer';

import { ApiError } from './http';
import { MAX_PASSWORD_BYTES } from './password';

const EMAIL_PATTERN = /^[^\s@]+@[^\s@]+\.[^\s@]+$/;
const CONTROL_CHARACTERS = /[\u0000-\u001f\u007f]/;
const PROJECT_ID_PATTERN = /^peroxo_pj_[A-Za-z0-9_-]{10,64}$/;

const MIN_PASSWORD_CHARACTERS = 8;
const MAX_PASSWORD_CHARACTERS = 128;
const MAX_PROJECT_NAME_CHARACTERS = 80;

export function requireEmail(value: unknown): string {
  if (typeof value !== 'string') {
    throw new ApiError(400, 'Enter a valid email address');
  }

  const email = value.trim().toLowerCase();
  if (email.length < 3 || email.length > 254 || !EMAIL_PATTERN.test(email)) {
    throw new ApiError(400, 'Enter a valid email address');
  }

  const localPart = email.slice(0, email.lastIndexOf('@'));
  if (localPart.length > 64) {
    throw new ApiError(400, 'Enter a valid email address');
  }

  return email;
}

export function requirePassword(value: unknown): string {
  if (typeof value !== 'string') {
    throw new ApiError(
      400,
      `Password must be ${MIN_PASSWORD_CHARACTERS}-${MAX_PASSWORD_CHARACTERS} characters`,
    );
  }

  const characters = Array.from(value).length;
  if (
    characters < MIN_PASSWORD_CHARACTERS ||
    characters > MAX_PASSWORD_CHARACTERS ||
    Buffer.byteLength(value, 'utf8') > MAX_PASSWORD_BYTES
  ) {
    throw new ApiError(
      400,
      `Password must be ${MIN_PASSWORD_CHARACTERS}-${MAX_PASSWORD_CHARACTERS} characters`,
    );
  }

  return value;
}

export function requireProjectName(value: unknown): string {
  if (typeof value !== 'string') {
    throw new ApiError(400, 'Project name is required');
  }

  const name = value.trim();
  const characters = Array.from(name).length;
  if (
    characters < 1 ||
    characters > MAX_PROJECT_NAME_CHARACTERS ||
    CONTROL_CHARACTERS.test(name)
  ) {
    throw new ApiError(
      400,
      `Project name must be 1-${MAX_PROJECT_NAME_CHARACTERS} characters`,
    );
  }

  return name;
}

export function requireKeyAction(value: unknown): 'create' | 'rotate' {
  if (value !== 'create' && value !== 'rotate') {
    throw new ApiError(400, "action must be 'create' or 'rotate'");
  }
  return value;
}

export function requireProjectId(value: unknown): string {
  if (typeof value !== 'string' || !PROJECT_ID_PATTERN.test(value)) {
    throw new ApiError(400, 'Invalid project id');
  }
  return value;
}
