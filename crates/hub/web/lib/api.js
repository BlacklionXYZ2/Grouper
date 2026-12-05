// The hub's HTTP API, signed in with the session cookie.
// Every request sends `X-Grouper: 1`: the hub refuses cookie-authenticated changes
// without it, and other sites can't add it (see crates/hub/src/session.rs).

export class ApiError extends Error {
  constructor(status, message, { noHub = false } = {}) {
    super(message);
    this.status = status;
    // True when the relay answered for a hub that isn't connected (503 with `relay: true`).
    this.noHub = noHub;
  }
}

/** The relay's own "your hub isn't connected" answer: 503 whose JSON carries `relay: true`. */
export function isNoHubResponse(status, data) {
  return status === 503 && Boolean(data) && typeof data === 'object' && data.relay === true;
}

/** Whether an error is the relay saying there is no hub. */
export function isNoHub(error) {
  return error instanceof ApiError && error.noHub;
}

export const NO_HUB_MESSAGE = 'No hub is connected, so this can’t be done right now.';

// While the page is in no-hub mode (lib/offline.js) changes aren't sent at all.
let hubOffline = false;
export function setHubOffline(value) {
  hubOffline = Boolean(value);
}

const listeners = new Set();
/** Called with every ApiError (used to notice a lost session). */
export function onApiError(fn) {
  listeners.add(fn);
}

/** Whether an error is a request the caller aborted (its view went away). */
export function isAbort(error) {
  return error?.name === 'AbortError';
}

/**
 * One request. `signal` (an AbortSignal) cancels it; an aborted request rejects
 * with the AbortError and isn't reported to the error listeners.
 */
export async function api(method, path, body, { signal } = {}) {
  if (hubOffline && method !== 'GET') throw new ApiError(503, NO_HUB_MESSAGE, { noHub: true });
  const init = {
    method,
    credentials: 'same-origin',
    cache: 'no-store',
    headers: { 'X-Grouper': '1', Accept: 'application/json' },
    signal,
  };
  if (body !== undefined) {
    init.headers['Content-Type'] = 'application/json';
    init.body = JSON.stringify(body);
  }
  let response;
  try {
    response = await fetch(path, init);
  } catch (e) {
    if (isAbort(e)) throw e;
    const error = new ApiError(0, "Can't reach the hub.");
    for (const fn of listeners) fn(error);
    throw error;
  }
  const text = await response.text();
  let data = null;
  if (text) {
    try {
      data = JSON.parse(text);
    } catch {
      data = text;
    }
  }
  if (!response.ok) {
    const message = (data && typeof data === 'object' && data.error) || (typeof data === 'string' && data) || response.statusText;
    const error = new ApiError(response.status, message, { noHub: isNoHubResponse(response.status, data) });
    for (const fn of listeners) fn(error);
    throw error;
  }
  return data;
}

export const get = (path, opts) => api('GET', path, undefined, opts);
export const post = (path, body, opts) => api('POST', path, body ?? {}, opts);
export const put = (path, body, opts) => api('PUT', path, body ?? {}, opts);
export const del = (path, opts) => api('DELETE', path, undefined, opts);

/** Query string from an object, skipping empty values. */
export function qs(params) {
  const s = new URLSearchParams();
  for (const [k, v] of Object.entries(params)) {
    if (v !== undefined && v !== null && v !== '') s.set(k, v);
  }
  const text = s.toString();
  return text ? `?${text}` : '';
}

export const enc = encodeURIComponent;

/** A message for people from an error. */
export function describe(error) {
  if (!(error instanceof ApiError)) return String(error?.message || error);
  if (error.noHub) return NO_HUB_MESSAGE;
  if (error.status === 403) return `${error.message}. This token can't act for you here; sign in with an admin token.`;
  return error.message;
}
