// "No hub" mode. Behind the relay (https://grouper.clockmillbarn.uk) the page can load while
// the account's hub isn't connected: the relay answers every API call with 503 and
// `relay: true`. Instead of a broken or sign-in screen the app stays navigable: no banner (the
// owner asked for none; the composer's placeholder says no hub is connected), controls that
// change something are disabled (and say why), and the page checks for the hub every 15 s and
// when the window gets focus.
// A hub serving the page directly never answers that way, so this never starts there.

import { get, isNoHub, onApiError, setHubOffline } from './api.js';

const RETRY_MS = 15000;
const REASON = "No hub is connected, so this can't be done right now.";
// What changes something (or needs the hub), outside the navigation.
const ACTIONS = [
  '.main .btn:not(.btn-ghost)',
  '.inspector .btn:not(.btn-ghost)',
  '.main .send-btn',
  '.main .composer textarea',
  '.main .model-btn',
  '.side-new',
  '.chat-menu-new',
].join(',');

let offline = false;
let hooks = { back: () => {}, signedOut: () => {} };
let observer = null;
let timer = 0;
let checking = false;

export function isOffline() {
  return offline;
}

/** Register what to do when the hub answers again (`back(me)`) or says the session is gone (`signedOut()`). */
export function initOffline(handlers) {
  hooks = { ...hooks, ...handlers };
  // Every API error is seen here: the first "no hub" answer switches the page over.
  onApiError((error) => {
    if (isNoHub(error)) enterOffline();
  });
}

export function enterOffline() {
  if (offline) return;
  offline = true;
  setHubOffline(true);
  document.documentElement.classList.add('no-hub');
  applyDisabled(document.body);
  observer = new MutationObserver((records) => {
    for (const r of records) {
      if (r.type === 'attributes') applyDisabled(r.target);
      else r.addedNodes.forEach((n) => n.nodeType === 1 && applyDisabled(n));
    }
  });
  observer.observe(document.body, { childList: true, subtree: true, attributes: true, attributeFilter: ['disabled'] });
  document.addEventListener('click', blockLinks, true);
  window.addEventListener('focus', check);
  timer = setInterval(check, RETRY_MS);
}

export function leaveOffline() {
  if (!offline) return;
  offline = false;
  setHubOffline(false);
  document.documentElement.classList.remove('no-hub');
  clearInterval(timer);
  observer?.disconnect();
  observer = null;
  document.removeEventListener('click', blockLinks, true);
  window.removeEventListener('focus', check);
  for (const el of document.querySelectorAll('[data-hub-off]')) {
    if (el.dataset.hubOff === 'button') el.disabled = false;
    el.removeAttribute('aria-disabled');
    if (el.dataset.hubTitle) el.title = el.dataset.hubTitle;
    else el.removeAttribute('title');
    delete el.dataset.hubOff;
    delete el.dataset.hubTitle;
  }
}

/** Ask the hub whether it is back; leave no-hub mode when it answers. */
export async function check() {
  if (!offline || checking) return;
  checking = true;
  try {
    const me = await get('/v1/session');
    leaveOffline();
    if (me?.signed_in) hooks.back(me);
    else hooks.signedOut();
  } catch (e) {
    if (e.status === 401) {
      leaveOffline();
      hooks.signedOut();
    }
    // Still no hub (or unreachable): stay in this mode and look again later.
  } finally {
    checking = false;
  }
}

function disable(el) {
  if (el.dataset.hubOff || el.hasAttribute('data-offline-ok')) return;
  el.dataset.hubOff = el.matches('a') ? 'link' : 'button';
  if (el.title) el.dataset.hubTitle = el.title;
  el.title = REASON;
  el.setAttribute('aria-disabled', 'true');
  if (el.dataset.hubOff === 'button') el.disabled = true;
}

function applyDisabled(root) {
  if (!(root instanceof Element)) return;
  // A control a view re-enabled (the composer does on every keystroke) goes back to disabled.
  if (root.matches(ACTIONS)) {
    if (root.dataset.hubOff === 'button') {
      if (!root.disabled) root.disabled = true;
    } else disable(root);
  }
  root.querySelectorAll(ACTIONS).forEach(disable);
}

function blockLinks(event) {
  const link = event.target instanceof Element ? event.target.closest('a[data-hub-off]') : null;
  if (link) event.preventDefault();
}

