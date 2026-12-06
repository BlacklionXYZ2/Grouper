// The chat's model picker: a covering panel (a full-height sheet on phones, a
// large centred overlay with a scrim on desktop), because there are many models.
//
// A modal <dialog> holding a combobox search field, an effort selector bar, and
// one listbox. Focus stays in the search field: typing filters, arrow keys move
// the active option (aria-activedescendant), Enter picks it, Escape closes and
// focus returns to the button that opened it.
//
// Layout: "Default model" at the top, followed directly by collapsible provider
// groups — Harnesses (Antigravity, Claude Code, Codex, Hermes, …) and API
// providers (OpenRouter, Radium, Anthropic, Google, Local, …). Antigravity
// model IDs that only differ by effort suffix (`-low`, `-medium`, `-high`,
// `-xhigh`) are collapsed into one model entry and controlled via the effort
// bar.

import { h, icon, setChildren, setText, setAttr } from '../lib/dom.js';
import { get, isAbort } from '../lib/api.js';
import { store, on, isAdmin, deviceName, deviceOnline, findDevice } from '../lib/store.js';
import { familyKey, familyMark, familyInfo } from '../lib/family.js';

let providersCache = null; // the last GET /v1/providers, shared between openings

// Provider groups collapse when large; the owner's choice per provider is remembered.
const COLLAPSE_ABOVE = 12;
const SHOW_FIRST = 50;
const GROUPS_KEY = 'grouper.mp.groups';

const DEFAULT_EFFORT_KEY = 'grouper.defaultEffort';
const EFFORT_ORDER = ['minimal', 'low', 'medium', 'high', 'xhigh', 'max'];
const EFFORT_LABELS = {
  minimal: 'Minimal',
  low: 'Low',
  medium: 'Medium',
  high: 'High',
  xhigh: 'XHigh',
  max: 'Max',
};

export function getDefaultEffort() {
  try {
    const v = (localStorage.getItem(DEFAULT_EFFORT_KEY) || '').trim().toLowerCase();
    return ['low', 'medium', 'high', 'xhigh'].includes(v) ? v : 'medium';
  } catch {
    return 'medium';
  }
}

export function setDefaultEffort(effort) {
  const v = (effort || '').trim().toLowerCase();
  try {
    if (!['low', 'medium', 'high', 'xhigh'].includes(v) || v === 'medium') {
      localStorage.removeItem(DEFAULT_EFFORT_KEY);
    } else {
      localStorage.setItem(DEFAULT_EFFORT_KEY, v);
    }
  } catch {
    /* storage unavailable */
  }
}

export function isClaudeCodeHarness(m, provider) {
  if (!isHarnessModel(m, provider)) return false;
  const slug = String(provider?.options?.harness || '').toLowerCase();
  const pid = String(m?.provider_id || '').toLowerCase();
  return slug === 'claude-code' || pid.startsWith('claude-code@');
}

export function antigravityVariantsFor(modelId, models = store.models) {
  const entry = models.find((x) => x.id === modelId);
  if (!entry) return null;
  const parsed = parseAntigravityEffort(entry, null);
  if (!parsed) return null;
  const variants = new Map();
  for (const m of models) {
    if (m.provider_id !== entry.provider_id) continue;
    const p = parseAntigravityEffort(m, null);
    if (p && p.baseModel === parsed.baseModel) {
      variants.set(p.effort, m);
    }
  }
  return {
    baseModel: parsed.baseModel,
    displayName: parsed.displayName,
    currentEffort: parsed.effort,
    variants,
  };
}

function loadGroupPrefs() {
  try {
    const raw = JSON.parse(localStorage.getItem(GROUPS_KEY) || '{}');
    return raw && typeof raw === 'object' && !Array.isArray(raw) ? raw : {};
  } catch {
    return {};
  }
}

function saveGroupPref(pid, expanded) {
  try {
    const prefs = loadGroupPrefs();
    prefs[pid] = Boolean(expanded);
    localStorage.setItem(GROUPS_KEY, JSON.stringify(prefs));
  } catch {
    // storage unavailable: the choice lasts for this opening only
  }
}

export function price(n) {
  return n < 0.1 && n > 0 ? n.toFixed(3) : n.toFixed(2);
}

function isLocalUrl(url) {
  if (!url) return false;
  try {
    const host = new URL(url).hostname.replace(/^\[|\]$/g, '').toLowerCase();
    return host === 'localhost' || host === '::1' || host.startsWith('127.') || host.endsWith('.local') || host.endsWith('.localhost');
  } catch {
    return false;
  }
}

const HARNESS_NAMES = {
  'claude-code': 'Claude Code',
  codex: 'Codex',
  antigravity: 'Antigravity',
  grok: 'Grok',
  hermes: 'Hermes',
  pi: 'pi',
  opencode: 'OpenCode',
  cursor: 'Cursor',
};

export function isHarnessModel(m, provider) {
  return Boolean(m?.kind === 'harness' || provider?.kind === 'harness');
}

export function harnessDeviceId(m, provider) {
  if (m?.device_id) return m.device_id;
  if (provider?.via_device) return provider.via_device;
  const pid = String(m?.provider_id || provider?.id || '');
  const at = pid.indexOf('@');
  return at >= 0 ? pid.slice(at + 1) : '';
}

export function harnessCliName(m, provider) {
  const optName = typeof provider?.options?.display_name === 'string' ? provider.options.display_name.trim() : '';
  if (optName) return optName;
  const optSlug = typeof provider?.options?.harness === 'string' ? provider.options.harness.trim() : '';
  const pid = String(m?.provider_id || provider?.id || '');
  const pidSlug = pid.includes('@') ? pid.slice(0, pid.indexOf('@')) : '';
  const slug = optSlug || pidSlug;
  return HARNESS_NAMES[slug] || slug || 'Harness';
}

export function harnessSignInInfo(provider) {
  const opts = provider?.options;
  if (!opts || typeof opts !== 'object') return null;
  if (opts.installed === false) return { label: 'Not installed', tone: 'muted' };
  if (opts.sign_in === 'expired') return { label: 'Expired', tone: 'warn' };
  if (opts.sign_in === 'signed_in' || opts.signed_in === true) return { label: 'Signed in', tone: 'ok' };
  if (opts.sign_in === 'not_signed_in' || opts.signed_in === false) return { label: 'Not signed in', tone: 'muted' };
  return null;
}

export function isLocalModel(m, provider) {
  if (isHarnessModel(m, provider)) return false;
  return Boolean(m.local || provider?.via_device || isLocalUrl(provider?.base_url));
}

/** Parse an Antigravity model's base model & effort suffix (`-low`, `-medium`, `-high`, `-xhigh`, `-max`, `-minimal`). */
export function parseAntigravityEffort(m, provider) {
  if (!isHarnessModel(m, provider)) return null;
  const slug = String(provider?.options?.harness || '').toLowerCase();
  const pid = String(m?.provider_id || '').toLowerCase();
  if (slug !== 'antigravity' && !pid.startsWith('antigravity@')) return null;

  const modelId = String(m?.model || '').trim();
  const match = modelId.match(/^(.*?)-(minimal|low|medium|high|xhigh|max)$/i);
  if (!match) return null;
  const baseModel = match[1];
  const effort = match[2].toLowerCase();
  const rawDisplay = String(m?.display_name || baseModel).trim();
  const displayName = rawDisplay.replace(/\s*\((Minimal|Low|Medium|High|XHigh|Max)\)\s*$/i, '').trim() || baseModel;
  return { baseModel, effort, displayName };
}

export function cleanModelDisplayName(m, provider = null) {
  if (!m) return '';
  const parsed = parseAntigravityEffort(m, provider);
  if (parsed) return parsed.displayName;
  if (isHarnessModel(m, provider)) return m.display_name || m.model || m.id;
  return m.display_name || m.id;
}

/** At most one right-aligned badge: Harness, Local (with host device if remote-hosted) or Free. */
export function modelBadge(m, provider, { right = false } = {}) {
  if (isHarnessModel(m, provider)) {
    return h('span', { class: ['badge', 'accent', right && 'mp-badge'] }, 'Harness');
  }
  if (isLocalModel(m, provider)) {
    const host = provider?.via_device ? deviceName(provider.via_device) : '';
    return h('span', { class: ['badge', 'ok', right && 'mp-badge'] }, host ? `Local · ${host}` : 'Local');
  }
  if (m.free) return h('span', { class: ['badge', 'ok', right && 'mp-badge'] }, 'Free');
  return null;
}

function priceText(m, isLocal) {
  const known = m.input_price > 0 || m.output_price > 0;
  if (!m.free) return known ? `$${price(m.input_price)} in · $${price(m.output_price)} out / 1M` : 'No price set';
  return isLocal ? 'Free' : null;
}

function roleTitle(role) {
  return role === 'standard' ? 'Standard model' : 'Orchestrator model';
}

function pickVariantForEffort(item, effort) {
  if (!item?.variants) return item?.modelEntry || item;
  if (effort && item.variants.has(effort)) return item.variants.get(effort);
  for (const fallback of ['medium', 'high', 'low', 'xhigh', 'max', 'minimal']) {
    if (item.variants.has(fallback)) return item.variants.get(fallback);
  }
  return item.variants.values().next().value;
}

/**
 * Open the picker. `role` is 'orchestrator' or 'standard', `current` the chosen
 * registry id ('' for the default), `effort` the current effort level (defaults
 * to `getDefaultEffort()`). Resolves with the picked model id ('' = default), or
 * `undefined` when closed without a choice.
 */
export function openModelPicker({ role, current = '', effort = '', opener = null }) {
  return new Promise((resolve) => {
    const aborter = new AbortController();
    let done = false;
    let activeKey = null;
    const targetEffort = (effort || getDefaultEffort()).toLowerCase();
    let options = [];
    const groupPrefs = loadGroupPrefs();
    const touched = new Set();
    const showAll = new Set();
    const withCurrent = new Set(store.models.filter((m) => current && m.id === current).map((m) => m.provider_id));
    const itemByKey = new Map();

    const titleEl = h('h2', { id: 'mp-title' }, roleTitle(role));
    const currentEl = h('p', { class: 'caption', id: 'mp-current' });
    const closeBtn = h(
      'button',
      {
        class: 'icon-btn mp-close',
        type: 'button',
        'aria-label': 'Close model picker',
        onclick: () => close(undefined),
      },
      h('span', { class: 'mp-close-mobile', 'aria-hidden': 'true' }, icon('back')),
      h('span', { class: 'mp-close-desktop', 'aria-hidden': 'true' }, icon('close')),
    );
    const search = h('input', {
      id: 'mp-search',
      class: 'input mp-search-input',
      type: 'text',
      role: 'combobox',
      'aria-expanded': 'true',
      'aria-controls': 'mp-list',
      'aria-autocomplete': 'list',
      'aria-describedby': 'mp-current mp-help',
      'aria-label': 'Search models',
      placeholder: 'Search by name, provider, family or role',
      autocomplete: 'off',
      spellcheck: 'false',
      autocapitalize: 'off',
      oninput: () => {
        activeKey = null;
        render();
      },
      onkeydown: onSearchKey,
    });
    const help = h('p', { class: 'visually-hidden', id: 'mp-help' }, 'Arrow keys move through the models, Enter chooses, Escape closes.');
    const countEl = h('p', { class: 'visually-hidden', role: 'status' });
    const list = h('div', { id: 'mp-list', class: 'mp-list', role: 'listbox', 'aria-label': `${roleTitle(role)} choices` });
    const emptyEl = h('p', { class: 'mp-empty hint', hidden: true });
    const providerNote = h('p', { class: 'hint mp-provider-note', hidden: true });
    const scroller = h('div', { class: 'mp-body', tabindex: '0', role: 'region', 'aria-label': 'Model list' }, providerNote, list, emptyEl);

    const dialog = h(
      'dialog',
      { class: 'sheet-dialog model-picker', 'aria-labelledby': 'mp-title', 'aria-describedby': 'mp-current' },
      h(
        'div',
        { class: 'mp-head' },
        h('div', { class: 'sheet-head-row mp-head-row' }, titleEl, closeBtn),
        currentEl,
        h('div', { class: 'mp-search' }, icon('search'), search),
        help,
        countEl,
      ),
      scroller,
    );

    function close(value) {
      if (done) return;
      done = true;
      aborter.abort();
      offModels();
      offDevices();
      if (dialog.open) dialog.close();
      dialog.remove();
      if (opener?.isConnected) opener.focus({ preventScroll: true });
      resolve(value);
    }

    function chooseOption(el) {
      if (!el || el.getAttribute('aria-disabled') === 'true') return;
      const item = itemByKey.get(el.dataset.key);
      if (item?.kind === 'antigravity-group') {
        const chosen = pickVariantForEffort(item, targetEffort);
        close(chosen.id);
        return;
      }
      close(el.dataset.value || '');
    }

    dialog.addEventListener('cancel', (e) => {
      e.preventDefault();
      close(undefined);
    });
    dialog.addEventListener('click', (e) => {
      if (e.target === dialog) close(undefined);
    });

    function onSearchKey(e) {
      if (e.isComposing) return;
      if (e.key === 'Escape') {
        e.preventDefault();
        e.stopPropagation();
        close(undefined);
        return;
      }
      if (e.key === 'Enter') {
        e.preventDefault();
        const el = options.find((o) => o.dataset.key === activeKey);
        if (el?.dataset.action) activateNav(el);
        else chooseOption(el);
        return;
      }
      const moves = { ArrowDown: 1, ArrowUp: -1, PageDown: 8, PageUp: -8 };
      if (e.key in moves && options.length) {
        e.preventDefault();
        const i = options.findIndex((o) => o.dataset.key === activeKey);
        const next = i < 0 ? 0 : Math.max(0, Math.min(options.length - 1, i + moves[e.key]));
        setActive(options[next].dataset.key, true);
      }
    }

    function setActive(key, scroll) {
      activeKey = key;
      let activeEl = null;
      for (const o of options) {
        const isActive = o.dataset.key === key;
        o.classList.toggle('active', isActive);
        if (isActive) activeEl = o;
      }
      setAttr(search, 'aria-activedescendant', activeEl ? activeEl.id : null);
      if (activeEl && scroll) activeEl.scrollIntoView({ block: 'nearest' });
    }

    function isExpanded(pid, count) {
      if (touched.has(pid)) return Boolean(groupPrefs[pid]);
      if (withCurrent.has(pid)) return true;
      if (typeof groupPrefs[pid] === 'boolean') return groupPrefs[pid];
      return count <= COLLAPSE_ABOVE;
    }

    function activateNav(el) {
      const pid = el.dataset.pid;
      if (el.dataset.action === 'toggle') {
        const count = Number(el.dataset.count) || 0;
        const next = !isExpanded(pid, count);
        groupPrefs[pid] = next;
        touched.add(pid);
        saveGroupPref(pid, next);
      } else if (el.dataset.action === 'showall') {
        showAll.add(pid);
      }
      activeKey = el.dataset.key;
      render();
      search.focus({ preventScroll: true });
    }

    function providerList() {
      return providersCache || [];
    }

    function roleDefault() {
      return store.models.find((m) => m.roles.includes(role)) || null;
    }

    function renderCurrent() {
      const d = roleDefault();
      const providers = new Map(providerList().map((p) => [p.id, p]));
      const curEntry = current ? store.models.find((m) => m.id === current) : null;
      const curLabel = current
        ? (curEntry ? cleanModelDisplayName(curEntry, providers.get(curEntry.provider_id)) : current)
        : '';
      const defLabel = d ? cleanModelDisplayName(d, providers.get(d.provider_id)) : '';
      setText(
        currentEl,
        current ? `Current: ${curLabel}` : `Current: Default model${defLabel ? ` (uses ${defLabel})` : ''}`,
      );
    }

    function matches(m, words, provider) {
      if (!words.length) return true;
      const fam = familyInfo(familyKey(m));
      const harness = isHarnessModel(m, provider);
      const devId = harness ? harnessDeviceId(m, provider) : '';
      const dev = devId ? findDevice(devId) : null;
      const host = harness
        ? (devId ? deviceName(devId) : '')
        : (provider?.via_device ? deviceName(provider.via_device) : '');
      const local = isLocalModel(m, provider);
      const hay = [
        m.id,
        m.model,
        m.display_name || '',
        m.provider_id,
        provider?.kind || '',
        harness ? `${harnessCliName(m, provider)} harness subscription` : '',
        harness && m.can_orchestrate ? 'orchestrates mcp' : '',
        dev ? (dev.online ? 'online' : 'offline') : '',
        host,
        m.roles.join(' '),
        fam.key === 'unknown' ? '' : `${fam.label} ${fam.maker}`,
        harness ? '' : (m.free ? 'free' : 'paid'),
        local ? 'local' : '',
      ]
        .join(' ')
        .toLowerCase();
      return words.every((w) => hay.includes(w));
    }

    function optionEl(value, key, idx, content, selected, { disabled = false } = {}) {
      const el = h(
        'div',
        {
          id: `mp-opt-${idx}`,
          class: ['mp-option', selected && 'selected', disabled && 'is-disabled'],
          role: 'option',
          'aria-selected': selected ? 'true' : 'false',
          'aria-disabled': disabled ? 'true' : null,
          dataset: { value, key },
        },
        content,
        selected ? h('span', { class: 'mp-check', 'aria-hidden': 'true' }, icon('check')) : null,
      );
      if (!disabled) {
        el.addEventListener('click', () => chooseOption(el));
      }
      return el;
    }

    function antigravityGroupOption(group, idx, keyPrefix) {
      const rep = pickVariantForEffort(group, targetEffort);
      const famKey = familyKey(rep);
      const cliName = harnessCliName(rep, group.provider);
      const devId = harnessDeviceId(rep, group.provider);
      const dev = devId ? findDevice(devId) : null;
      const devOnline = devId ? deviceOnline(devId) : false;
      const devName = devId ? deviceName(devId) : 'unknown device';
      const canOrch = [...group.variants.values()].some((v) => v.can_orchestrate);
      const disabled = role === 'orchestrator' && !canOrch;
      const isSelected = Boolean(current) && [...group.variants.values()].some((v) => v.id === current);
      const key = `${keyPrefix}:agy:${group.baseModel}`;
      itemByKey.set(key, { kind: 'antigravity-group', ...group });

      const effortsList = EFFORT_ORDER.filter((e) => group.variants.has(e)).map((e) => EFFORT_LABELS[e] || e).join(' / ');
      const subItems = [
        h('span', { class: 'mp-opt-provider' }, `${cliName} on ${devName}`),
        (dev || devId === 'hub') ? h('span', null, devOnline ? 'online' : 'offline') : null,
        h('span', { class: 'mp-price' }, `Efforts: ${effortsList}`),
        role === 'orchestrator'
          ? h('span', { class: 'mp-opt-note' }, canOrch ? 'Orchestrates via MCP' : 'Standard chats and threads only')
          : null,
      ];
      return optionEl(
        rep.id,
        key,
        idx,
        h(
          'div',
          { class: ['mp-opt-main', 'has-fam', `fam-${famKey}`] },
          familyMark(famKey),
          h(
            'div',
            { class: 'mp-opt-text' },
            h(
              'div',
              { class: 'mp-opt-line' },
              h('span', { class: 'mp-opt-id' }, group.displayName),
              modelBadge(rep, group.provider, { right: true }),
            ),
            h('div', { class: 'meta mp-opt-meta mp-opt-sub' }, subItems),
          ),
        ),
        isSelected,
        { disabled },
      );
    }

    function harnessOption(m, idx, keyPrefix, provider) {
      const famKey = familyKey(m);
      const cliName = harnessCliName(m, provider);
      const devId = harnessDeviceId(m, provider);
      const dev = devId ? findDevice(devId) : null;
      const devOnline = devId ? deviceOnline(devId) : false;
      const devName = devId ? deviceName(devId) : 'unknown device';
      const canOrch = Boolean(m.can_orchestrate);
      const disabled = role === 'orchestrator' && !canOrch;
      const key = `${keyPrefix}:${m.id}`;
      itemByKey.set(key, { kind: 'single', modelEntry: m, provider });
      const subItems = [
        h('span', { class: 'mp-opt-provider' }, `${cliName} on ${devName}`),
        (dev || devId === 'hub') ? h('span', null, devOnline ? 'online' : 'offline') : null,
        h('span', { class: 'mp-price' }, 'Subscription'),
        role === 'orchestrator'
          ? h('span', { class: 'mp-opt-note' }, canOrch ? 'Orchestrates via MCP' : 'Standard chats and threads only')
          : m.roles.includes(role)
            ? h('span', null, `${role} default`)
            : null,
      ];
      return optionEl(
        m.id,
        key,
        idx,
        h(
          'div',
          { class: ['mp-opt-main', 'has-fam', `fam-${famKey}`] },
          familyMark(famKey),
          h(
            'div',
            { class: 'mp-opt-text' },
            h(
              'div',
              { class: 'mp-opt-line' },
              h('span', { class: 'mp-opt-id' }, m.display_name || m.model || m.id),
              modelBadge(m, provider, { right: true }),
            ),
            h('div', { class: 'meta mp-opt-meta mp-opt-sub' }, subItems),
          ),
        ),
        current === m.id,
        { disabled },
      );
    }

    function modelOption(m, idx, keyPrefix, provider) {
      const famKey = familyKey(m);
      const isLocal = isLocalModel(m, provider);
      const key = `${keyPrefix}:${m.id}`;
      itemByKey.set(key, { kind: 'single', modelEntry: m, provider });
      const badge = modelBadge(m, provider, { right: true });
      const pText = priceText(m, isLocal);
      const subItems = [
        h('span', { class: 'mp-opt-provider' }, m.provider_id || 'Unknown provider'),
        pText ? h('span', { class: 'mp-price' }, pText) : null,
        m.roles.includes(role) ? h('span', null, `${role} default`) : null,
      ];
      return optionEl(
        m.id,
        key,
        idx,
        h(
          'div',
          { class: ['mp-opt-main', 'has-fam', `fam-${famKey}`] },
          familyMark(famKey),
          h(
            'div',
            { class: 'mp-opt-text' },
            h(
              'div',
              { class: 'mp-opt-line' },
              h('span', { class: 'mp-opt-id' }, m.display_name || m.id),
              badge,
            ),
            h('div', { class: 'meta mp-opt-meta mp-opt-sub' }, subItems),
          ),
        ),
        current === m.id,
      );
    }

    function buildHarnessItems(models, provider) {
      const items = [];
      const agyGroups = new Map();
      for (const m of models) {
        const parsed = parseAntigravityEffort(m, provider);
        if (parsed) {
          let g = agyGroups.get(parsed.baseModel);
          if (!g) {
            g = {
              kind: 'antigravity-group',
              baseModel: parsed.baseModel,
              displayName: parsed.displayName,
              provider,
              variants: new Map(),
            };
            agyGroups.set(parsed.baseModel, g);
            items.push(g);
          }
          g.variants.set(parsed.effort, m);
        } else {
          items.push({ kind: 'single', model: m });
        }
      }
      return items;
    }

    function render() {
      itemByKey.clear();
      const words = search.value.toLowerCase().split(/\s+/).filter(Boolean);
      const filtering = words.length > 0;
      const providers = new Map(providerList().map((p) => [p.id, p]));
      const providersKnown = Boolean(providersCache);
      const shown = store.models.filter((m) => matches(m, words, providers.get(m.provider_id)));
      const harnessShown = shown.filter((m) => isHarnessModel(m, providers.get(m.provider_id)));
      const apiShown = shown.filter((m) => !isHarnessModel(m, providers.get(m.provider_id)));

      let idx = 0;
      const parts = [];

      const d = roleDefault();
      itemByKey.set('default', { kind: 'default' });
      parts.push(
        optionEl(
          '',
          'default',
          idx++,
          h(
            'div',
            { class: 'mp-opt-main' },
            h('span', { class: 'fam-mark fam-default', 'aria-hidden': 'true' }, icon('models')),
            h(
              'div',
              { class: 'mp-opt-text' },
              h('div', { class: 'mp-opt-line' }, h('span', { class: 'mp-opt-id' }, 'Default model')),
              h('div', { class: 'mp-opt-meta meta mp-opt-sub' }, h('span', null, d ? `Uses ${cleanModelDisplayName(d, providers.get(d.provider_id))}` : `The hub's ${role} default`)),
            ),
          ),
          current === '',
        ),
      );

      // 1. Harness providers (each harness@device is a collapsible group)
      const harnessByProvider = new Map();
      for (const m of harnessShown) {
        if (!harnessByProvider.has(m.provider_id)) harnessByProvider.set(m.provider_id, []);
        harnessByProvider.get(m.provider_id).push(m);
      }
      const harnessProviderIds = [...harnessByProvider.keys()].sort((a, b) => {
        const pa = providers.get(a);
        const pb = providers.get(b);
        const la = `${harnessCliName(harnessByProvider.get(a)[0], pa)} ${deviceName(harnessDeviceId(harnessByProvider.get(a)[0], pa))}`;
        const lb = `${harnessCliName(harnessByProvider.get(b)[0], pb)} ${deviceName(harnessDeviceId(harnessByProvider.get(b)[0], pb))}`;
        return la.localeCompare(lb) || a.localeCompare(b);
      });

      harnessProviderIds.forEach((pid, g) => {
        const p = providers.get(pid);
        const signIn = harnessSignInInfo(p);
        if (signIn && signIn.tone !== 'ok') return;
        const rawModels = harnessByProvider.get(pid).sort((a, b) => a.model.localeCompare(b.model) || a.id.localeCompare(b.id));
        const items = buildHarnessItems(rawModels, p);
        const first = rawModels[0];
        const cliName = harnessCliName(first, p);
        const devId = harnessDeviceId(first, p);
        const dev = devId ? findDevice(devId) : null;
        const devOnline = devId ? deviceOnline(devId) : false;
        const devLabel = devId ? deviceName(devId) : 'Unknown device';
        const labelId = `mp-hg-${g}`;
        const rowsId = `mp-hrows-${g}`;
        const total = items.length;
        const expanded = filtering || isExpanded(pid, total);
        const header = h(
          'button',
          {
            type: 'button',
            id: `mp-opt-${idx++}`,
            class: ['mp-provider', 'mp-nav', expanded && 'is-open'],
            'aria-expanded': expanded ? 'true' : 'false',
            'aria-controls': rowsId,
            tabindex: '-1',
            dataset: { key: `hdr:${pid}`, action: 'toggle', pid, count: String(total) },
            onclick: (e) => activateNav(e.currentTarget),
          },
          icon(expanded ? 'down' : 'chevron'),
          h('span', { class: 'mp-provider-id', id: labelId }, `${cliName} · ${devLabel} · ${total}`),
          h('span', { class: 'badge accent' }, 'Harness'),
          signIn && signIn.tone !== 'ok'
            ? h('span', { class: ['badge', signIn.tone] }, signIn.label)
            : (dev || devId === 'hub')
              ? h('span', { class: ['badge', devOnline ? 'ok' : 'muted'] }, devOnline ? 'Online' : 'Offline')
              : null,
        );
        const rows = [];
        if (expanded) {
          for (const item of items) {
            if (item.kind === 'antigravity-group') rows.push(antigravityGroupOption(item, idx++, pid));
            else rows.push(harnessOption(item.model, idx++, pid, p));
          }
        }
        parts.push(
          h(
            'div',
            { class: 'mp-group', role: 'group', 'aria-labelledby': labelId },
            header,
            h('div', { class: 'mp-rows', id: rowsId, role: 'none' }, rows),
          ),
        );
      });

      // 2. API providers (each provider_id is a collapsible group directly, no "Other" bucket)
      const byProvider = new Map();
      for (const m of apiShown) {
        if (!byProvider.has(m.provider_id)) byProvider.set(m.provider_id, []);
        byProvider.get(m.provider_id).push(m);
      }
      const providerIds = [...byProvider.keys()].sort((a, b) => a.localeCompare(b));

      providerIds.forEach((pid, g) => {
        const p = providers.get(pid);
        const models = byProvider.get(pid).sort((a, b) => a.id.localeCompare(b.id));
        const labelId = `mp-g-${g}`;
        const rowsId = `mp-rows-${g}`;
        const total = models.length;
        const expanded = filtering || isExpanded(pid, total);
        const capped = expanded && !filtering && total > SHOW_FIRST && !showAll.has(pid);
        const header = h(
          'button',
          {
            type: 'button',
            id: `mp-opt-${idx++}`,
            class: ['mp-provider', 'mp-nav', expanded && 'is-open'],
            'aria-expanded': expanded ? 'true' : 'false',
            'aria-controls': rowsId,
            tabindex: '-1',
            dataset: { key: `hdr:${pid}`, action: 'toggle', pid, count: String(total) },
            onclick: (e) => activateNav(e.currentTarget),
          },
          icon(expanded ? 'down' : 'chevron'),
          h('span', { class: 'mp-provider-id', id: labelId }, `${pid || 'API'} · ${total}`),
          p?.kind ? h('span', { class: 'badge' }, p.kind) : null,
          p ? h('span', { class: ['badge', p.has_key ? 'ok' : 'muted'] }, p.has_key ? 'Key set' : 'No key') : null,
          p?.via_device ? h('span', { class: 'badge muted' }, `via ${deviceName(p.via_device)}`) : null,
          providersKnown && !p ? h('span', { class: 'badge warn' }, 'Unknown provider') : null,
        );
        const rows = [];
        if (expanded) {
          for (const m of capped ? models.slice(0, SHOW_FIRST) : models) rows.push(modelOption(m, idx++, pid, p));
          if (capped) {
            rows.push(
              h(
                'button',
                {
                  type: 'button',
                  id: `mp-opt-${idx++}`,
                  class: 'mp-showall mp-nav',
                  tabindex: '-1',
                  dataset: { key: `all:${pid}`, action: 'showall', pid },
                  onclick: (e) => activateNav(e.currentTarget),
                },
                `Show all ${total}`,
              ),
            );
          }
        }
        parts.push(
          h(
            'div',
            { class: 'mp-group', role: 'group', 'aria-labelledby': labelId },
            header,
            h('div', { class: 'mp-rows', id: rowsId, role: 'none' }, rows),
          ),
        );
      });

      setChildren(list, parts);
      options = [...list.querySelectorAll('[role="option"], .mp-nav')];

      const count = shown.length;
      emptyEl.hidden = count > 0 || !filtering;
      setText(emptyEl, filtering ? `No models match “${search.value.trim()}”. Default model is still available.` : '');
      setText(countEl, filtering ? (count === 1 ? '1 model matches' : `${count} models match`) : '');

      const keep = activeKey && options.some((o) => o.dataset.key === activeKey);
      let nextKey = keep ? activeKey : null;
      if (!nextKey) {
        if (filtering && options.length > 1) {
          const firstEnabled = options.find((o, i) => i > 0 && !o.dataset.action && o.getAttribute('aria-disabled') !== 'true');
          nextKey = firstEnabled ? firstEnabled.dataset.key : options[0].dataset.key;
        } else {
          const match = options.find((o) => {
            if (o.dataset.action) return false;
            if (o.dataset.value === current) return true;
            const item = itemByKey.get(o.dataset.key);
            return item?.kind === 'antigravity-group' && [...item.variants.values()].some((v) => v.id === current);
          });
          nextKey = match ? match.dataset.key : options[0]?.dataset.key || 'default';
        }
      }
      setActive(nextKey, false);
      renderCurrent();
    }

    async function refreshProviders() {
      if (!isAdmin()) return;
      try {
        const list = (await get('/v1/providers', { signal: aborter.signal })) || [];
        if (aborter.signal.aborted) return;
        const changed = JSON.stringify(list) !== JSON.stringify(providersCache);
        providersCache = list;
        providerNote.hidden = true;
        if (changed && !done) render();
      } catch (err) {
        if (isAbort(err) || aborter.signal.aborted) return;
        if (!providersCache) {
          providerNote.hidden = false;
          setText(providerNote, 'Provider details (kind, key) could not be loaded. Models are still grouped by provider.');
        }
      }
    }

    const offModels = on('models', () => {
      if (!done) render();
    });
    const offDevices = on('devices', () => {
      if (!done) render();
    });

    render();
    document.body.append(dialog);
    dialog.showModal();
    search.focus();
    requestAnimationFrame(() => {
      const el = options.find((o) => o.dataset.key === activeKey);
      el?.scrollIntoView({ block: 'nearest' });
    });
    refreshProviders();
  });
}
