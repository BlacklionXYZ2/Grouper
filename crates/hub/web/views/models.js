// Model registry: models grouped by provider (edit, refresh catalog prices, run probes, delete),
// what threads and probes taught it (stats), proposals waiting for you,
// priority rules, and importing a model from a provider's catalog.

import { h, icon, setChildren, keepFocus } from '../lib/dom.js';
import { get, post, put, del, qs, enc, describe, isAbort } from '../lib/api.js';
import { store, isAdmin, deviceName, deviceOnline, findDevice } from '../lib/store.js';
import { loadModels } from '../lib/live.js';
import { bar, sheet, confirmAction, toast, toastError, skeleton, errorBanner, guardWrites } from '../lib/ui.js';
import { num, usd, pct, duration, ago, plural } from '../lib/format.js';
import { familyKey, familyMark } from '../lib/family.js';
import { keySwatch } from './key-color.js';
import { isLocalModel, isHarnessModel, harnessDeviceId, harnessCliName, harnessSignInInfo, parseAntigravityEffort, modelBadge, price } from './model-picker.js';

const CONSTRAINTS = ['local', 'remote', 'free', 'paid'];
const PREFERS = ['cheapest', 'local', 'free'];
const ROLES = ['orchestrator', 'standard', 'thread'];
const COLLAPSED_KEY = 'grouper.models.collapsed';

const PROVIDER_CATALOG = [
  { id: 'anthropic', label: 'Anthropic', kind: 'anthropic', preset: 'anthropic', base_url: 'https://api.anthropic.com' },
  { id: 'openai', label: 'OpenAI', kind: 'openai', preset: 'openai', base_url: 'https://api.openai.com/v1' },
  { id: 'gemini', label: 'Google Gemini', kind: 'openai', preset: 'gemini', base_url: 'https://generativelanguage.googleapis.com/v1beta/openai' },
  { id: 'openrouter', label: 'OpenRouter', kind: 'openai', preset: 'openrouter', base_url: 'https://openrouter.ai/api/v1' },
  { id: 'deepseek', label: 'DeepSeek', kind: 'openai', preset: 'deepseek', base_url: 'https://api.deepseek.com/v1' },
  { id: 'kimi', label: 'Kimi (Moonshot)', kind: 'openai', preset: 'kimi', base_url: 'https://api.moonshot.ai/v1' },
  { id: 'minimax', label: 'MiniMax', kind: 'openai', preset: 'minimax', base_url: 'https://api.minimax.io/v1' },
  { id: 'alibaba', label: 'Alibaba (Qwen)', kind: 'openai', preset: 'alibaba', base_url: 'https://dashscope-intl.aliyuncs.com/compatible-mode/v1' },
  { id: 'xai', label: 'xAI (Grok)', kind: 'openai', preset: 'xai', base_url: 'https://api.x.ai/v1' },
  { id: 'groq', label: 'Groq', kind: 'openai', preset: 'groq', base_url: 'https://api.groq.com/openai/v1' },
  { id: 'mistral', label: 'Mistral', kind: 'openai', preset: 'mistral', base_url: 'https://api.mistral.ai/v1' },
  { id: 'together', label: 'Together', kind: 'openai', preset: 'together', base_url: 'https://api.together.xyz/v1' },
  { id: 'fireworks', label: 'Fireworks', kind: 'openai', preset: 'fireworks', base_url: 'https://api.fireworks.ai/inference/v1' },
  { id: 'perplexity', label: 'Perplexity', kind: 'openai', preset: 'perplexity', base_url: 'https://api.perplexity.ai' },
  { id: 'custom', label: 'Custom endpoint', kind: 'openai', preset: 'generic', base_url: '' },
];

function collapsedProviders() {
  try {
    const raw = JSON.parse(localStorage.getItem(COLLAPSED_KEY) || '[]');
    return new Set(Array.isArray(raw) ? raw.filter((id) => typeof id === 'string') : []);
  } catch {
    return new Set();
  }
}

function rememberCollapsed(id, isOpen) {
  try {
    const set = collapsedProviders();
    if (isOpen) set.delete(id);
    else set.add(id);
    localStorage.setItem(COLLAPSED_KEY, JSON.stringify([...set]));
  } catch {
    /* storage unavailable */
  }
}

function providerPlace(provider) {
  if (!provider) return '';
  if (provider.via_device) return `via ${deviceName(provider.via_device)}`;
  if (!provider.base_url) return '';
  try {
    return new URL(provider.base_url).host;
  } catch {
    return '';
  }
}

function isOpenRouterProvider(provider) {
  if (!provider?.base_url) return false;
  try {
    const host = new URL(provider.base_url).hostname.toLowerCase();
    return host === 'openrouter.ai' || host.endsWith('.openrouter.ai');
  } catch {
    return false;
  }
}

export function renderModels(container, { id: targetId = null } = {}) {
  const admin = isAdmin();
  // #/models/<id>: open that model's group, bring its row into view and focus it,
  // once, on the first list that loads.
  let pendingTarget = targetId || null;
  const body = h('div', { class: 'view-body' });
  container.append(h('section', { class: 'view' }, bar({ title: 'Models', caption: 'Registry, stats, proposals and rules' }), body));

  const slots = {
    proposals: h('section', { class: 'section', 'aria-labelledby': 'm-proposals' }),
    models: h('section', { class: 'section', 'aria-labelledby': 'm-models' }),
    stats: h('section', { class: 'section', 'aria-labelledby': 'm-stats' }),
    rules: h('section', { class: 'section', 'aria-labelledby': 'm-rules' }),
    import: h('section', { class: 'section', id: 'model-import', 'aria-labelledby': 'm-import' }),
  };
  body.append(slots.proposals, slots.models, slots.stats, slots.rules, slots.import);

  const head = (id, title, extra) => h('div', { class: 'section-head' }, h('h2', { id }, title), extra || null);
  // Leaving the view cancels its reads; writes are paused while offline.
  const aborter = new AbortController();
  const { signal } = aborter;
  const unguard = guardWrites(body);
  let providersById = new Map();
  // Unknown is only for a provider id missing from a list we actually loaded.
  // A failed or non-admin fetch must not file every model under Unknown.
  let providersLoaded = false;

  async function ensureProviders() {
    if (!admin) return [];
    try {
      const list = (await get('/v1/providers', { signal })) || [];
      providersById = new Map(list.map((p) => [p.id, p]));
      providersLoaded = true;
      return list;
    } catch (err) {
      if (isAbort(err)) throw err;
      return [...providersById.values()];
    }
  }

  function groupModels(models) {
    const apiModels = [];
    const harnessModels = [];
    for (const m of models) {
      const p = providersById.get(m.provider_id);
      if (isHarnessModel(m, p)) harnessModels.push(m);
      else apiModels.push(m);
    }

    const buckets = new Map();
    for (const m of apiModels) {
      const id = m.provider_id || '';
      if (!buckets.has(id)) buckets.set(id, []);
      buckets.get(id).push(m);
    }
    for (const list of buckets.values()) list.sort((a, b) => a.id.localeCompare(b.id));

    let apiGroups;
    if (!providersLoaded) {
      apiGroups = [...buckets.keys()].sort((a, b) => a.localeCompare(b)).map((id) => ({
        key: id || '__unknown__',
        title: id || 'Unknown provider',
        provider: null,
        models: buckets.get(id),
        unknown: !id,
      }));
    } else {
      apiGroups = [...providersById.keys()]
        .sort((a, b) => a.localeCompare(b))
        .filter((id) => providersById.get(id)?.kind !== 'harness' && buckets.has(id))
        .map((id) => ({
          key: id,
          title: id,
          provider: providersById.get(id),
          models: buckets.get(id),
          unknown: false,
        }));
      const unknown = [];
      for (const [id, list] of buckets) {
        if (!providersById.has(id)) unknown.push(...list);
      }
      unknown.sort((a, b) => a.id.localeCompare(b.id));
      if (unknown.length) {
        apiGroups.push({ key: '__unknown__', title: 'Unknown provider', provider: null, models: unknown, unknown: true });
      }
    }

    const harnessBuckets = new Map();
    for (const m of harnessModels) {
      const devId = harnessDeviceId(m, providersById.get(m.provider_id)) || '__unknown__';
      if (!harnessBuckets.has(devId)) harnessBuckets.set(devId, []);
      harnessBuckets.get(devId).push(m);
    }
    const harnessProvidersByDevice = new Map();
    if (providersLoaded) {
      for (const p of providersById.values()) {
        if (p.kind !== 'harness') continue;
        const devId = harnessDeviceId(null, p) || '__unknown__';
        if (!harnessProvidersByDevice.has(devId)) harnessProvidersByDevice.set(devId, []);
        harnessProvidersByDevice.get(devId).push(p);
        if (!harnessBuckets.has(devId)) harnessBuckets.set(devId, []);
      }
    }

    const harnessGroups = [...harnessBuckets.keys()].map((devId) => {
      const list = harnessBuckets.get(devId);
      list.sort((a, b) => {
        const ca = harnessCliName(a, providersById.get(a.provider_id));
        const cb = harnessCliName(b, providersById.get(b.provider_id));
        return ca.localeCompare(cb) || a.model.localeCompare(b.model) || a.id.localeCompare(b.id);
      });
      const devProviders = (harnessProvidersByDevice.get(devId) || []).slice().sort((a, b) =>
        harnessCliName(null, a).localeCompare(harnessCliName(null, b)) || a.id.localeCompare(b.id),
      );
      return {
        key: `harness:${devId}`,
        deviceId: devId === '__unknown__' ? '' : devId,
        title: devId === '__unknown__' ? 'Unknown device' : deviceName(devId),
        providers: devProviders,
        models: list,
      };
    });
    harnessGroups.sort((a, b) => a.title.localeCompare(b.title) || a.key.localeCompare(b.key));

    return { apiGroups, harnessGroups };
  }

  async function deleteModel(m) {
    if (!(await confirmAction({ title: `Delete ${m.id}?`, body: 'It leaves the registry. Conversations pinned to it fall back to the default.', confirmLabel: 'Delete', danger: true }))) return;
    try {
      await del(`/v1/models/${enc(m.id)}`);
      toast(`Deleted ${m.id}.`);
      renderModelList();
    } catch (err) {
      toastError(err);
    }
  }

  function modelActions(m, withText) {
    const provider = providersById.get(m.provider_id);
    const harness = isHarnessModel(m, provider);
    const isCatalog = !harness && isOpenRouterProvider(provider);
    const btn = (visible, label, ic, title, onclick) =>
      withText
        ? h('button', { class: 'btn btn-sm', type: 'button', 'data-write': true, 'aria-label': label, onclick }, icon(ic), visible)
        : h('button', { class: 'icon-btn', type: 'button', 'data-write': true, 'aria-label': label, title, onclick }, icon(ic));
    return h(
      'div',
      { class: withText ? 'bar-actions' : 'table-actions' },
      btn('Edit', `Edit ${m.id}`, 'edit', 'Edit model', () => openEditModelSheet(m)),
      isCatalog ? btn('Refresh prices', `Refresh prices for ${m.id}`, 'refresh', 'Refresh prices from catalog', (e) => refreshModelPrices(m, e.currentTarget)) : null,
      !harness ? btn('Run probes', `Run probes for ${m.id}`, 'play', 'Run probes', () => openProbeSheet(m)) : null,
      btn('Delete', `Delete ${m.id}`, 'trash', 'Delete', () => deleteModel(m)),
    );
  }

  function narrowCard(m) {
    const famKey = familyKey(m);
    const provider = providersById.get(m.provider_id) || null;
    const harness = isHarnessModel(m, provider);
    const badge = modelBadge(m, provider, { right: true });
    const known = m.input_price > 0 || m.output_price > 0;
    const priceText = harness
      ? 'Subscription'
      : !m.free
        ? (known ? `$${price(m.input_price)} in · $${price(m.output_price)} out / 1M` : 'No price set')
        : isLocalModel(m, provider) ? 'Free' : null;
    const cliName = harness ? harnessCliName(m, provider) : '';
    const devId = harness ? harnessDeviceId(m, provider) : '';
    const signIn = harness ? harnessSignInInfo(provider) : null;
    const titleText = harness ? (m._groupDisplayName || m.display_name || m.model) : m.id;
    const modelLine = harness ? `${cliName} · ${m._baseModel || m.model}` : `${m.provider_id} / ${m.model}`;
    return h(
      'li',
      { class: 'list-row model-row', dataset: { modelId: m.id } },
      h(
        'div',
        { class: ['model-row-main', 'has-fam', `fam-${famKey}`] },
        familyMark(famKey),
        h(
          'div',
          { class: 'grow' },
          h('div', { class: 'model-row-head' }, h('div', { class: 'row-title' }, titleText), badge),
          h(
            'div',
            { class: 'row-sub model-row-sub' },
            harness
              ? [
                  h('span', { class: 'mono' }, modelLine),
                  h('span', null, `${cliName} on ${devId ? deviceName(devId) : 'unknown device'}`),
                  h('span', null, m._effortsLabel ? `Efforts: ${m._effortsLabel}` : 'Subscription'),
                  h('span', null, m.can_orchestrate ? 'Orchestrates via MCP' : 'Standard chats and threads only'),
                  signIn ? h('span', { class: ['badge', signIn.tone] }, signIn.label) : null,
                ]
              : [
                  h('span', { class: 'mono' }, modelLine),
                  priceText ? h('span', null, priceText) : null,
                ],
          ),
          h(
            'div',
            { class: 'meta' },
            h('span', null, m.roles.length ? m.roles.join(', ') : 'No roles'),
            m.context_window ? h('span', null, `${num(m.context_window)} ctx`) : null,
            m.use_cases ? h('span', null, m.use_cases) : null,
          ),
        ),
      ),
      admin ? modelActions(m, true) : null,
    );
  }

  function cacheNote(m) {
    if (m.cache_read_price !== null && m.cache_read_price !== undefined) {
      const write = m.cache_write_price !== null && m.cache_write_price !== undefined ? ` / ${m.cache_write_price.toFixed(2)}` : '';
      return `cache ${m.cache_read_price.toFixed(2)}${write}`;
    }
    if (m.cache_write_price !== null && m.cache_write_price !== undefined) return `cache write ${m.cache_write_price.toFixed(2)}`;
    return '';
  }

  function wideRow(m) {
    const famKey = familyKey(m);
    const provider = providersById.get(m.provider_id) || null;
    const badge = modelBadge(m, provider);
    const note = cacheNote(m);
    return h(
      'tr',
      { class: 'model-row', dataset: { modelId: m.id } },
      h(
        'td',
        { class: 'wrap' },
        h('div', { class: ['model-id-cell', 'has-fam', `fam-${famKey}`] }, familyMark(famKey), h('strong', null, m.id)),
        m.use_cases ? h('div', { class: 'row-sub model-use-cases' }, m.use_cases) : null,
      ),
      h('td', { class: 'mono' }, `${m.provider_id} / ${m.model}`, note ? h('div', { class: 'hint' }, note) : null),
      h('td', null, m.roles.length ? m.roles.join(', ') : '—'),
      h('td', null, badge || h('span', { class: 'hint' }, '—')),
      h('td', { class: 'num' }, m.context_window ? num(m.context_window) : '—'),
      h('td', { class: 'num' }, m.input_price.toFixed(2)),
      h('td', { class: 'num' }, m.output_price.toFixed(2)),
      h('td', null, admin ? modelActions(m, false) : null),
    );
  }

  function collapseHarnessModels(models) {
    const effortOrder = ['minimal', 'low', 'medium', 'high', 'xhigh', 'max'];
    const effortLabels = { minimal: 'Minimal', low: 'Low', medium: 'Medium', high: 'High', xhigh: 'XHigh', max: 'Max' };
    const out = [];
    const agyGroups = new Map();
    for (const m of models) {
      const provider = providersById.get(m.provider_id) || null;
      const parsed = parseAntigravityEffort(m, provider);
      if (parsed) {
        const key = `${m.provider_id}:${parsed.baseModel}`;
        let g = agyGroups.get(key);
        if (!g) {
          g = {
            ...m,
            _groupDisplayName: parsed.displayName,
            _baseModel: parsed.baseModel,
            _efforts: new Map(),
          };
          agyGroups.set(key, g);
          out.push(g);
        }
        g._efforts.set(parsed.effort, m);
        if (parsed.effort === 'medium') {
          Object.assign(g, m, {
            _groupDisplayName: parsed.displayName,
            _baseModel: parsed.baseModel,
            _efforts: g._efforts,
          });
        }
      } else {
        out.push(m);
      }
    }
    for (const item of out) {
      if (item._efforts) {
        const list = effortOrder.filter((e) => item._efforts.has(e)).map((e) => effortLabels[e] || e);
        item._effortsLabel = list.join(' / ');
      }
    }
    return out;
  }

  function harnessWideRow(m) {
    const famKey = familyKey(m);
    const provider = providersById.get(m.provider_id) || null;
    const cliName = harnessCliName(m, provider);
    const signIn = harnessSignInInfo(provider);
    const ver = typeof provider?.options?.version === 'string' ? provider.options.version.trim() : '';
    const canOrch = Boolean(m.can_orchestrate);
    const title = m._groupDisplayName || m.display_name || m.model;
    const modelLine = `${cliName} · ${m._baseModel || m.model}`;
    return h(
      'tr',
      { class: 'model-row', dataset: { modelId: m.id } },
      h(
        'td',
        { class: 'wrap' },
        h('div', { class: ['model-id-cell', 'has-fam', `fam-${famKey}`] }, familyMark(famKey), h('strong', null, title)),
        m.use_cases ? h('div', { class: 'row-sub model-use-cases' }, m.use_cases) : null,
      ),
      h(
        'td',
        { class: 'mono' },
        modelLine,
        m._effortsLabel ? h('div', { class: 'hint' }, `Efforts: ${m._effortsLabel}`) : null,
        ver ? h('div', { class: 'hint' }, `v${ver}`) : null,
      ),
      h('td', null, m.roles.length ? m.roles.join(', ') : '—'),
      h('td', null, h('span', { class: ['badge', canOrch ? 'accent' : 'muted'] }, canOrch ? 'Orchestrates via MCP' : 'Standard & threads')),
      h('td', null, signIn ? h('span', { class: ['badge', signIn.tone] }, signIn.label) : h('span', { class: 'hint' }, '—')),
      h('td', { class: 'num' }, m.context_window ? num(m.context_window) : '—'),
      h('td', null, 'Subscription'),
      h('td', null, admin ? modelActions(m, false) : null),
    );
  }

  function harnessDeviceSection(group, narrow, collapsed) {
    const dev = group.deviceId ? findDevice(group.deviceId) : null;
    const devOnline = group.deviceId ? deviceOnline(group.deviceId) : false;
    const displayModels = collapseHarnessModels(group.models);
    const summaryId = `provider-summary-${group.key}`;
    const summary = h(
      'summary',
      { id: summaryId },
      icon('chevron'),
      h(
        'span',
        { class: 'grow' },
        h('span', { class: 'provider-id' }, group.title),
        h(
          'span',
          { class: 'provider-meta' },
          h('span', { class: 'badge accent' }, 'Harness'),
          (dev || group.deviceId === 'hub')
            ? h('span', { class: ['badge', devOnline ? 'ok' : 'muted'] }, devOnline ? 'Online' : 'Offline')
            : null,
          group.providers.map((p) => {
            const signIn = harnessSignInInfo(p);
            if (!signIn) return null;
            return h('span', { class: ['badge', signIn.tone] }, `${harnessCliName(null, p)}: ${signIn.label.toLowerCase()}`);
          }),
          h('span', { class: 'badge muted' }, plural(displayModels.length, 'model')),
        ),
      ),
    );
    const body = !displayModels.length
      ? h('p', { class: 'hint card-pad' }, 'No active harness models on this device.')
      : narrow
        ? h('ul', { class: 'list' }, displayModels.map(narrowCard))
        : h(
            'div',
            { class: 'table-wrap', tabindex: '0', role: 'region', 'aria-label': `${group.title} harnesses` },
            h(
              'table',
              { class: 'table' },
              h(
                'thead',
                null,
                h(
                  'tr',
                  null,
                  ['Model', 'CLI / model', 'Roles', 'Mode', 'Sign-in', 'Context', 'Billing', admin ? 'Actions' : ''].map((t, i) =>
                    h('th', { class: i === 5 ? 'num' : null, scope: 'col' }, t),
                  ),
                ),
              ),
              h('tbody', null, displayModels.map(harnessWideRow)),
            ),
          );
    const details = h('details', { class: 'provider-group' }, summary, h('div', { class: 'provider-body' }, body));
    details.open = !collapsed.has(group.key);
    summary.addEventListener('click', () => rememberCollapsed(group.key, !details.open));
    return h('div', { class: 'provider-shell' }, details);
  }

  function providerSection(group, narrow, collapsed) {
    const provider = group.provider;
    const place = providerPlace(provider);
    const keyLabel = provider ? (provider.has_key ? 'key set' : 'no key') : '';
    const add = admin && !group.unknown
      ? h(
          'div',
          { class: 'bar-actions' },
          h(
            'button',
            {
              class: 'btn btn-sm provider-add',
              type: 'button',
              'data-write': true,
              'aria-label': `Sync models for ${group.title}`,
              onclick: async (e) => {
                const btn = e.currentTarget;
                btn.disabled = true;
                try {
                  const res = await post(`/v1/providers/${enc(group.key)}/sync-models`, {});
                  if (res?.error) toastError(new Error(res.error));
                  else toast(`Synced ${group.title}: ${res?.added ?? 0} added, ${res?.updated ?? 0} updated.`);
                  renderModelList();
                } catch (err) {
                  toastError(err);
                } finally {
                  btn.disabled = false;
                }
              },
            },
            icon('refresh'),
            'Sync models',
          ),
          h(
            'button',
            {
              class: 'btn btn-sm provider-add',
              type: 'button',
              'data-write': true,
              'aria-label': `Add model for ${group.title}`,
              onclick: () => focusImport(group.key),
            },
            'Add model',
          ),
        )
      : null;
    const summaryId = `provider-summary-${group.key}`;
    const summary = h(
      'summary',
      { id: summaryId },
      icon('chevron'),
      h(
        'span',
        { class: 'grow' },
        h('span', { class: 'provider-id' }, provider && 'color' in provider ? keySwatch(provider.color) : null, group.title),
        h(
          'span',
          { class: 'provider-meta' },
          provider?.kind ? h('span', { class: 'badge' }, provider.kind) : null,
          place ? h('span', { class: 'badge muted' }, place) : null,
          keyLabel ? h('span', { class: ['badge', provider.has_key ? 'ok' : 'muted'] }, keyLabel) : null,
          h('span', { class: 'badge muted' }, plural(group.models.length, 'model')),
        ),
      ),
    );
    const body = narrow
      ? h('ul', { class: 'list' }, group.models.map(narrowCard))
      : h(
          'div',
          { class: 'table-wrap', tabindex: '0', role: 'region', 'aria-label': `${group.title} models` },
          h(
            'table',
            { class: 'table' },
            h(
              'thead',
              null,
              h(
                'tr',
                null,
                ['Id', 'Provider model', 'Roles', 'Flags', 'Context', 'In $/M', 'Out $/M', admin ? 'Actions' : ''].map((t, i) =>
                  h('th', { class: i >= 4 && i <= 6 ? 'num' : null, scope: 'col' }, t),
                ),
              ),
            ),
            h('tbody', null, group.models.map(wideRow)),
          ),
        );
    const details = h('details', { class: 'provider-group' }, summary, h('div', { class: 'provider-body' }, body));
    details.open = !collapsed.has(group.key);
    // Save on click, not toggle. In Chrome the toggle event is queued after the
    // click returns, so a reload can win, and connecting an open <details> also
    // fires toggle and was erasing the stored id. During the click, `open` is
    // still the old state; the summary's default action flips it afterwards.
    summary.addEventListener('click', () => rememberCollapsed(group.key, !details.open));
    return h('div', { class: add ? 'provider-shell has-add' : 'provider-shell' }, add, details);
  }

  function focusImport(providerId) {
    const form = slots.import.querySelector('form');
    const field = form?.elements?.provider;
    if (field && providerId) {
      if (field.tagName === 'SELECT') {
        const has = [...field.options].some((opt) => opt.value === providerId);
        if (has) field.value = providerId;
      } else {
        field.value = providerId;
      }
    }
    (form || slots.import).scrollIntoView({ block: 'nearest' });
    field?.focus({ preventScroll: true });
  }

  // ---- models
  async function renderModelList() {
    setChildren(slots.models, head('m-models', 'Models'), skeleton(3));
    try {
      await Promise.all([loadModels(), ensureProviders()]);
      if (signal.aborted) return;
    } catch (err) {
      if (isAbort(err)) return;
      setChildren(slots.models, head('m-models', 'Models'), errorBanner(err, renderModelList));
      return;
    }
    const models = store.models;
    const narrow = matchMedia('(max-width: 760px)').matches;
    const { apiGroups, harnessGroups } = groupModels(models);
    if (!apiGroups.length && !harnessGroups.length) {
      setChildren(
        slots.models,
        head('m-models', 'Models'),
        h('div', { class: 'card card-pad' }, h('p', null, 'No models yet. Add a provider key in ', h('a', { href: '#/settings' }, 'Settings'), ', then import a model below.')),
      );
      showTarget();
      return;
    }
    const collapsed = collapsedProviders();
    const unavailable =
      admin && !providersLoaded
        ? h('p', { class: 'hint' }, 'Provider details are unavailable, so groups are named by the provider id stored on each model.')
        : null;
    keepFocus(slots.models, () => {
      setChildren(
        slots.models,
        head('m-models', 'Models'),
        unavailable,
        apiGroups.length && harnessGroups.length ? h('h3', { class: 'models-subsection' }, 'API models') : null,
        ...apiGroups.map((group) => providerSection(group, narrow, collapsed)),
        harnessGroups.length ? h('h3', { class: 'models-subsection' }, 'Harnesses (subscriptions)') : null,
        ...harnessGroups.map((group) => harnessDeviceSection(group, narrow, collapsed)),
        apiGroups.length
          ? h('p', { class: 'hint' }, 'Prices are USD per million tokens. Edit a model to change roles, prices (including cache prices), context window, use cases or local flag.')
          : null,
      );
    });
    showTarget();
  }

  /** The deep-linked model: expand its group, scroll to it, mark it briefly, focus it. */
  function showTarget() {
    if (!pendingTarget) return;
    const id = pendingTarget;
    pendingTarget = null;
    const row = [...slots.models.querySelectorAll('.model-row')].find((el) => el.dataset.modelId === id);
    if (!row) {
      toast(`No model “${id}” in the registry. Showing all models.`);
      return;
    }
    const details = row.closest('details');
    if (details) details.open = true; // not remembered: collapsing stays the person's choice
    const still = matchMedia('(prefers-reduced-motion: reduce)').matches;
    row.setAttribute('tabindex', '-1');
    row.classList.add('is-target');
    row.addEventListener('blur', () => row.removeAttribute('tabindex'), { once: true });
    setTimeout(() => row.classList.remove('is-target'), 2400);
    row.scrollIntoView({ block: 'center', behavior: still ? 'auto' : 'smooth' });
    // Don't take focus from something the person moved to while the list loaded.
    const active = document.activeElement;
    const free = !active || active === document.body || active === container.querySelector('h1') || active === container.closest('main');
    if (free) row.focus({ preventScroll: true });
  }

  async function refreshModelPrices(m, btn) {
    if (btn) btn.disabled = true;
    try {
      const updated = await post(`/v1/models/${enc(m.id)}/refresh-prices`);
      toast(`Refreshed ${m.id}: $${updated.input_price.toFixed(2)} in / $${updated.output_price.toFixed(2)} out per 1M.`);
      renderModelList();
    } catch (err) {
      toastError(err);
      if (btn) btn.disabled = false;
    }
  }

  function openEditModelSheet(m) {
    const provider = providersById.get(m.provider_id);
    const harness = isHarnessModel(m, provider);
    const extraRoles = (m.roles || []).filter((r) => !ROLES.includes(r));
    sheet((close) => {
      const errBox = h('div', { class: 'banner error', role: 'alert', hidden: true });
      const roleBoxes = ROLES.map((r) => {
        const disabled = harness && r === 'orchestrator' && !m.can_orchestrate;
        return {
          role: r,
          disabled,
          input: h('input', { type: 'checkbox', name: `role-${r}`, checked: (m.roles || []).includes(r), disabled }),
        };
      });
      const inputPrice = h('input', { class: 'input mono', type: 'number', min: '0', step: 'any', required: true, value: String(m.input_price ?? 0) });
      const outputPrice = h('input', { class: 'input mono', type: 'number', min: '0', step: 'any', required: true, value: String(m.output_price ?? 0) });
      const cacheRead = h('input', {
        class: 'input mono',
        type: 'number',
        min: '0',
        step: 'any',
        placeholder: 'Provider default',
        value: m.cache_read_price !== null && m.cache_read_price !== undefined ? String(m.cache_read_price) : '',
      });
      const cacheWrite = h('input', {
        class: 'input mono',
        type: 'number',
        min: '0',
        step: 'any',
        placeholder: 'Provider default',
        value: m.cache_write_price !== null && m.cache_write_price !== undefined ? String(m.cache_write_price) : '',
      });
      const contextWindow = h('input', { class: 'input mono', type: 'number', min: '0', step: '1', inputmode: 'numeric', value: String(m.context_window ?? 0) });
      const useCases = h('textarea', { class: 'textarea', rows: 3, placeholder: 'What this model is good for…', value: m.use_cases || '' });
      const localCheck = h('input', { type: 'checkbox', checked: Boolean(m.local) });
      const freeCheck = h('input', { type: 'checkbox', checked: Boolean(m.free) });

      function parsePrice(el, label, optional) {
        const raw = el.value.trim();
        if (!raw) {
          if (optional) return null;
          throw new Error(`${label} is required.`);
        }
        const n = Number(raw);
        if (!Number.isFinite(n) || n < 0) throw new Error(`${label} must be zero or more.`);
        return n;
      }

      const saveBtn = h('button', { class: 'btn btn-primary', type: 'submit', form: 'edit-model-form' }, 'Save changes');
      const form = h(
        'form',
        {
          id: 'edit-model-form',
          class: 'stack',
          onsubmit: async (e) => {
            e.preventDefault();
            errBox.hidden = true;
            let body;
            try {
              const inP = parsePrice(inputPrice, 'Input price', false);
              const outP = parsePrice(outputPrice, 'Output price', false);
              const crP = parsePrice(cacheRead, 'Cache read price', true);
              const cwP = parsePrice(cacheWrite, 'Cache write price', true);
              const ctxRaw = contextWindow.value.trim();
              const ctx = ctxRaw ? Number(ctxRaw) : 0;
              if (!Number.isFinite(ctx) || ctx < 0 || !Number.isInteger(ctx)) {
                throw new Error('Context window must be a whole number (zero or more).');
              }
              const roles = [...roleBoxes.filter((b) => !b.disabled && b.input.checked).map((b) => b.role), ...extraRoles];
              body = {
                id: m.id,
                provider_id: m.provider_id,
                model: m.model,
                input_price: inP,
                output_price: outP,
                cache_read_price: crP,
                cache_write_price: cwP,
                context_window: ctx,
                use_cases: useCases.value.trim(),
                free: freeCheck.checked,
                roles,
                local: localCheck.checked,
                modalities: m.modalities || [],
                kind: m.kind || 'api',
                device_id: m.device_id ?? null,
                can_orchestrate: Boolean(m.can_orchestrate),
                source: m.source || 'manual',
                hidden: Boolean(m.hidden),
                hidden_reason: m.hidden_reason ?? null,
                last_seen: m.last_seen ?? null,
                display_name: m.display_name ?? null,
                price_source: m.price_source || 'manual',
                tools: m.tools || 'unknown',
              };
            } catch (valErr) {
              errBox.textContent = valErr.message;
              errBox.hidden = false;
              return;
            }
            saveBtn.disabled = true;
            try {
              await put(`/v1/models/${enc(m.id)}`, body);
              toast(`Saved ${m.id}.`);
              close(true);
              renderModelList();
              renderProposals();
            } catch (err) {
              errBox.textContent = describe(err);
              errBox.hidden = false;
              saveBtn.disabled = false;
            }
          },
        },
        errBox,
        h(
          'fieldset',
          { class: 'row-form plain' },
          h('legend', { class: 'field-label' }, 'Default roles'),
          roleBoxes.map((b) =>
            h(
              'label',
              { class: 'check' },
              b.input,
              b.disabled ? `${b.role} (standard chats & threads only)` : b.role,
            ),
          ),
        ),
        h(
          'div',
          { class: 'form-grid' },
          h('label', { class: 'field' }, h('span', null, 'Input price ($/1M)'), inputPrice),
          h('label', { class: 'field' }, h('span', null, 'Output price ($/1M)'), outputPrice),
          h('label', { class: 'field' }, h('span', null, 'Cache read ($/1M, optional)'), cacheRead),
          h('label', { class: 'field' }, h('span', null, 'Cache write ($/1M, optional)'), cacheWrite),
        ),
        h('label', { class: 'field' }, h('span', null, 'Context window (tokens)'), contextWindow),
        h('label', { class: 'field' }, h('span', null, 'Use cases'), useCases),
        h(
          'fieldset',
          { class: 'row-form plain' },
          h('legend', { class: 'field-label' }, 'Flags'),
          h('label', { class: 'check' }, localCheck, 'Local (runs on your own hardware)'),
          h('label', { class: 'check' }, freeCheck, 'Free'),
        ),
      );

      return {
        title: `Edit ${m.id}`,
        caption: `${m.provider_id} / ${m.model}`,
        body: [form],
        foot: [h('button', { class: 'btn', type: 'button', onclick: () => close(false) }, 'Cancel'), saveBtn],
        onOpen: () => roleBoxes[0].input.focus(),
      };
    });
  }

  function openProbeSheet(m) {
    sheet((close) => {
      const content = h(
        'div',
        { class: 'stack' },
        h('p', { class: 'hint' }, 'Running the built-in probe suite (code, writing, research, data, tool use). Probes count towards usage and respect the daily budget.'),
        skeleton(4),
      );
      const rerunBtn = h('button', { class: 'btn', type: 'button', hidden: true, onclick: () => run() }, icon('play'), 'Run again');
      const closeBtn = h('button', { class: 'btn btn-primary', type: 'button', onclick: () => close() }, 'Close');

      async function run() {
        rerunBtn.hidden = true;
        setChildren(
          content,
          h('p', { class: 'hint', role: 'status' }, `Running probes on ${m.id}… this may take a few seconds.`),
          skeleton(4),
        );
        try {
          const report = await post(`/v1/models/${enc(m.id)}/probe`);
          renderReport(report);
          // Refresh proposals, stats and models in the background.
          stats = null;
          renderProposals();
          renderStats();
          renderModelList();
        } catch (err) {
          setChildren(content, errorBanner(err, run));
        } finally {
          rerunBtn.hidden = false;
        }
      }

      function renderReport(report) {
        const proposalSlot = h('div');
        if (report.proposal_id && report.proposal_text) {
          const decideHere = async (accept) => {
            try {
              await post(`/v1/registry/proposals/${report.proposal_id}`, { accept });
              toast(accept ? 'Proposal accepted.' : 'Proposal rejected.');
              setChildren(proposalSlot, h('div', { class: 'banner info' }, icon('check'), h('span', { class: 'grow' }, accept ? 'Use-case proposal accepted.' : 'Use-case proposal rejected.')));
              renderProposals();
              renderModelList();
            } catch (err) {
              toastError(err);
            }
          };
          setChildren(
            proposalSlot,
            h(
              'div',
              { class: 'callout stack' },
              h('div', { class: 'field-label' }, 'Proposed use cases'),
              h('div', null, report.proposal_text),
              h(
                'div',
                { class: 'bar-actions' },
                h('button', { class: 'btn btn-sm', type: 'button', onclick: () => decideHere(false) }, 'Reject'),
                h('button', { class: 'btn btn-sm btn-primary', type: 'button', onclick: () => decideHere(true) }, 'Accept proposal'),
              ),
            ),
          );
        }
        setChildren(
          content,
          h(
            'div',
            { class: 'probe-summary' },
            h('span', { class: ['badge', report.passed === report.total ? 'accent' : 'warn'] }, `${report.passed}/${report.total} passed`),
            h('span', { class: 'hint' }, `${(report.total_latency_ms / 1000).toFixed(1)}s total`),
            h('span', { class: 'hint' }, `${num(report.total_tokens)} tokens`),
            h('span', { class: 'hint' }, `${usd(report.total_cost)} est.`),
          ),
          report.stopped_reason ? h('div', { class: 'banner warn', role: 'status' }, icon('warning'), h('span', { class: 'grow' }, report.stopped_reason)) : null,
          h(
            'ul',
            { class: 'list card' },
            (report.results || []).map((r) =>
              h(
                'li',
                { class: 'list-row' },
                h(
                  'div',
                  { class: 'grow' },
                  h(
                    'div',
                    { class: 'row-title row-badges' },
                    r.id,
                    h('span', { class: ['badge', r.passed ? 'accent' : 'danger'] }, r.passed ? 'Pass' : 'Fail'),
                  ),
                  h('div', { class: 'row-sub' }, r.detail),
                  h(
                    'div',
                    { class: 'meta' },
                    h('span', null, `${r.latency_ms < 1000 ? `${r.latency_ms}ms` : `${(r.latency_ms / 1000).toFixed(1)}s`}`),
                    h('span', null, `${num(r.input_tokens)} in / ${num(r.output_tokens)} out`),
                    h('span', null, usd(r.cost)),
                  ),
                ),
              ),
            ),
          ),
          proposalSlot,
        );
      }

      run();
      return {
        title: `Probes: ${m.id}`,
        caption: `${m.provider_id} / ${m.model}`,
        body: [content],
        foot: [rerunBtn, closeBtn],
      };
    });
  }

  // ---- proposals
  async function renderProposals() {
    if (!admin) {
      slots.proposals.hidden = true;
      return;
    }
    let list;
    try {
      list = (await get(`/v1/registry/proposals${qs({ status: 'pending' })}`, { signal })) || [];
    } catch (err) {
      if (isAbort(err)) return;
      setChildren(slots.proposals, head('m-proposals', 'Proposals'), errorBanner(err, renderProposals));
      return;
    }
    store.pendingProposals = list.length;
    slots.proposals.hidden = !list.length;
    setChildren(
      slots.proposals,
      head('m-proposals', `Proposals (${list.length})`),
      h('p', { class: 'section-note' }, 'Changes the registry suggests from threads, catalogs or probes. Nothing changes until you accept.'),
      h(
        'ul',
        { class: 'list card' },
        list.map((p) => {
          const model = store.models.find((m) => m.id === p.model_id);
          return h(
            'li',
            { class: 'list-row' },
            h(
              'div',
              { class: 'grow' },
              h('div', { class: 'row-title' }, `${p.model_id}: ${p.field.replace('_', ' ')}`),
              h('div', { class: 'row-sub' }, h('strong', null, 'Now: '), model?.[p.field] || '—'),
              h('div', { class: 'row-sub' }, h('strong', null, 'Proposed: '), p.text),
              h('div', { class: 'meta' }, h('span', null, p.reason), h('span', null, `from ${p.source}`), h('span', null, ago(p.created))),
            ),
            h(
              'div',
              { class: 'bar-actions' },
              h('button', { class: 'btn btn-sm', type: 'button', 'data-write': true, onclick: () => decide(p, false) }, 'Reject'),
              h('button', { class: 'btn btn-sm btn-primary', type: 'button', 'data-write': true, onclick: () => decide(p, true) }, 'Accept'),
            ),
          );
        }),
      ),
    );
  }

  async function decide(p, accept) {
    try {
      await post(`/v1/registry/proposals/${p.id}`, { accept });
      toast(accept ? 'Accepted.' : 'Rejected.');
    } catch (err) {
      toast(err.status === 409 ? 'Already decided.' : describe(err), 'error');
    }
    renderProposals();
    renderModelList();
  }

  // ---- stats
  let statsTab = 'models';
  let stats = null;
  async function renderStats() {
    if (!stats) {
      setChildren(slots.stats, head('m-stats', 'Stats'), skeleton(3));
      try {
        stats = await get('/v1/registry/stats', { signal });
      } catch (err) {
        if (isAbort(err)) return;
        setChildren(slots.stats, head('m-stats', 'Stats'), errorBanner(err, renderStats));
        return;
      }
    }
    const rows = (stats[statsTab] || []).slice().sort((a, b) => a.subject.localeCompare(b.subject) || a.task_type.localeCompare(b.task_type));
    const tabLabels = [
      ['models', 'Models'],
      ['devices', 'Devices'],
      ['probes', 'Probes'],
    ];
    const seg = h(
      'div',
      { class: 'seg', role: 'radiogroup', 'aria-label': 'Stats for' },
      tabLabels.map(([v, label]) =>
        h(
          'label',
          null,
          h('input', {
            type: 'radio',
            name: 'stats-tab',
            value: v,
            checked: statsTab === v,
            onchange: () => {
              statsTab = v;
              renderStats();
            },
          }),
          label,
        ),
      ),
    );
    const none = statsTab === 'probes' ? 'No probe runs' : 'No finished threads';
    setChildren(
      slots.stats,
      head('m-stats', 'Stats', seg),
      rows.length
        ? h(
            'div',
            { class: 'table-wrap', tabindex: '0', role: 'region', 'aria-label': 'Stats table' },
            h(
              'table',
              { class: 'table' },
              h('thead', null, h('tr', null, [statsTab === 'devices' ? 'Device' : 'Model', 'Task type', 'Done', 'Failed', 'Stopped', 'Success', 'Median', 'Mean cost', 'Grade', 'Rating'].map((t, i) => h('th', { class: i >= 2 ? 'num' : null, scope: 'col' }, t)))),
              h(
                'tbody',
                null,
                rows.map((r) =>
                  h(
                    'tr',
                    null,
                    h('td', null, r.subject),
                    h('td', null, r.task_type || 'all'),
                    h('td', { class: 'num' }, num(r.done)),
                    h('td', { class: 'num' }, num(r.failed)),
                    h('td', { class: 'num' }, num(r.stopped)),
                    h('td', { class: 'num' }, r.success_rate === null ? none : pct(r.success_rate)),
                    h('td', { class: 'num' }, r.median_duration_s === null ? '—' : duration(r.median_duration_s)),
                    h('td', { class: 'num' }, r.mean_cost === null ? '—' : usd(r.mean_cost)),
                    h('td', { class: 'num' }, r.mean_grade === null ? '—' : r.mean_grade.toFixed(1)),
                    h('td', { class: 'num' }, r.net_rating > 0 ? `+${r.net_rating}` : String(r.net_rating)),
                  ),
                ),
              ),
            ),
          )
        : h('p', { class: 'hint' }, `${none} yet.`),
      h('p', { class: 'hint' }, 'Routing uses a task type’s stats once three threads of that type have finished.'),
    );
  }

  // ---- rules
  async function renderRules() {
    if (!admin) {
      setChildren(slots.rules, head('m-rules', 'Priority rules'), h('p', { class: 'hint' }, 'Rules need an admin token.'));
      return;
    }
    let rules;
    try {
      rules = (await get('/v1/registry/rules', { signal })) || [];
    } catch (err) {
      if (isAbort(err)) return;
      setChildren(slots.rules, head('m-rules', 'Priority rules'), errorBanner(err, renderRules));
      return;
    }
    const summary = (r) =>
      [
        r.when_tag && `tag ${r.when_tag}`,
        r.when_task_type && `task ${r.when_task_type}`,
        r.require && `require ${r.require}`,
        r.forbid && `forbid ${r.forbid}`,
        r.prefer && `prefer ${r.prefer}`,
      ]
        .filter(Boolean)
        .join(' · ') || 'always';
    setChildren(
      slots.rules,
      head('m-rules', 'Priority rules'),
      h('p', { class: 'section-note' }, 'Rules filter and order models before stats choose one for a thread.'),
      rules.length
        ? h(
            'ul',
            { class: 'list card' },
            rules.map((r) =>
              h(
                'li',
                { class: 'list-row' },
                h('div', { class: 'grow' }, h('div', { class: 'row-title' }, r.text), h('div', { class: 'meta mono' }, summary(r.rule))),
                h(
                  'label',
                  { class: 'switch' },
                  h('input', {
                    type: 'checkbox',
                    role: 'switch',
                    'data-write': true,
                    checked: r.enabled,
                    'aria-label': `Rule enabled: ${r.text}`,
                    onchange: async (e) => {
                      try {
                        await post(`/v1/registry/rules/${r.id}`, { enabled: e.target.checked });
                      } catch (err) {
                        e.target.checked = !e.target.checked;
                        toastError(err);
                      }
                    },
                  }),
                ),
                h(
                  'button',
                  {
                    class: 'icon-btn',
                    'data-write': true,
                    type: 'button',
                    'aria-label': `Delete rule: ${r.text}`,
                    onclick: async () => {
                      if (!(await confirmAction({ title: 'Delete this rule?', body: `“${r.text}”`, confirmLabel: 'Delete', danger: true }))) return;
                      try {
                        await del(`/v1/registry/rules/${r.id}`);
                        renderRules();
                      } catch (err) {
                        toastError(err);
                      }
                    },
                  },
                  icon('trash'),
                ),
              ),
            ),
          )
        : null,
      ruleForm(rules.length === 0),
    );
  }

  function ruleForm(example) {
    const select = (name, options, label) =>
      h('label', { class: 'field' }, h('span', null, label), h('select', { class: 'select', name }, h('option', { value: '' }, '—'), options.map((o) => h('option', { value: o }, o))));
    const text = h('input', { class: 'input', name: 'text', required: true, placeholder: 'Sensitive data stays on this machine', value: example ? 'Sensitive data stays on this machine' : '' });
    const form = h(
      'form',
      {
        class: 'card card-pad',
        onsubmit: async (e) => {
          e.preventDefault();
          const f = new FormData(form);
          const rule = {};
          for (const k of ['when_tag', 'when_task_type', 'require', 'forbid', 'prefer']) {
            const v = String(f.get(k) || '').trim();
            if (v) rule[k] = v;
          }
          try {
            await post('/v1/registry/rules', { text: String(f.get('text')).trim(), rule });
            toast('Rule added.');
            renderRules();
          } catch (err) {
            toastError(err);
          }
        },
      },
      h('div', { class: 'field-label' }, 'Add a rule'),
      h('div', { class: 'row-form' }, h('label', { class: 'field' }, h('span', null, 'In your words'), text)),
      h(
        'div',
        { class: 'row-form' },
        h('label', { class: 'field' }, h('span', null, 'When tag'), h('input', { class: 'input', name: 'when_tag', placeholder: 'sensitive', value: example ? 'sensitive' : '' })),
        h('label', { class: 'field' }, h('span', null, 'When task type'), h('input', { class: 'input', name: 'when_task_type', placeholder: 'code' })),
        select('require', CONSTRAINTS, 'Require'),
        select('forbid', CONSTRAINTS, 'Forbid'),
        select('prefer', PREFERS, 'Prefer'),
      ),
      h('div', null, h('button', { class: 'btn btn-primary', type: 'submit', 'data-write': true }, icon('plus'), 'Add rule')),
    );
    if (example) requestAnimationFrame(() => (form.elements.require.value = 'local'));
    return form;
  }

  // ---- add API key & import
  async function renderImport() {
    if (!admin) {
      slots.import.hidden = true;
      return;
    }
    const apiProviders = (await ensureProviders()).filter((p) => p.kind !== 'harness');
    if (signal.aborted) return;

    // 1. Add API Key & automatically catalogue all models + prices from the endpoint.
    let selectedPreset = PROVIDER_CATALOG[0];
    const keyStatus = h('div', { role: 'status', class: 'hint' });
    const idInput = h('input', { class: 'input mono', name: 'id', required: true, value: selectedPreset.id });
    const kindSelect = h(
      'select',
      { class: 'select', name: 'kind' },
      h('option', { value: 'openai' }, 'openai (OpenAI-compatible)'),
      h('option', { value: 'anthropic' }, 'anthropic'),
    );
    kindSelect.value = selectedPreset.kind;
    const baseInput = h('input', { class: 'input mono', name: 'base_url', type: 'url', placeholder: 'https://api.example.com/v1', value: selectedPreset.base_url });
    const apiKeyInput = h('input', { class: 'input mono', name: 'api_key', type: 'password', autocomplete: 'off', required: true, placeholder: 'Paste API key…' });

    const presetButtons = PROVIDER_CATALOG.map((p) =>
      h(
        'button',
        {
          type: 'button',
          class: ['btn', 'btn-sm', p.id === selectedPreset.id ? 'btn-primary' : ''],
          onclick: () => {
            selectedPreset = p;
            idInput.value = p.id === 'custom' ? '' : p.id;
            kindSelect.value = p.kind;
            baseInput.value = p.base_url;
            for (const btn of presetButtons) {
              btn.classList.toggle('btn-primary', btn.dataset.presetId === p.id);
            }
            if (p.id === 'custom') idInput.focus();
            else apiKeyInput.focus();
          },
          dataset: { presetId: p.id },
        },
        p.label,
      ),
    );

    const keyForm = h(
      'form',
      {
        class: 'card card-pad stack',
        onsubmit: async (e) => {
          e.preventDefault();
          const pid = idInput.value.trim();
          const kind = kindSelect.value;
          const base_url = baseInput.value.trim() || null;
          const api_key = apiKeyInput.value.trim();
          if (!pid || !api_key) return;
          keyStatus.textContent = `Saving ${pid} and cataloguing models…`;
          try {
            await put(`/v1/providers/${enc(pid)}`, {
              id: pid,
              kind,
              base_url,
              api_key,
              options: { preset: selectedPreset.preset },
            });
            const sync = await post(`/v1/providers/${enc(pid)}/sync-models`, {});
            if (sync?.error) {
              keyStatus.textContent = `Key saved, but model sync failed: ${sync.error}`;
            } else {
              keyStatus.textContent = `Catalogued ${pid}: ${sync?.added ?? 0} added, ${sync?.updated ?? 0} updated.`;
            }
            apiKeyInput.value = '';
            providersLoaded = false;
            await ensureProviders();
            renderModelList();
            renderImport();
          } catch (err) {
            keyStatus.textContent = describe(err);
          }
        },
      },
      h('div', { class: 'field-label' }, 'Choose a provider'),
      h('div', { class: 'bar-actions', style: 'flex-wrap:wrap' }, presetButtons),
      h(
        'div',
        { class: 'row-form' },
        h('label', { class: 'field' }, h('span', null, 'Provider ID'), idInput),
        h('label', { class: 'field' }, h('span', null, 'API format'), kindSelect),
        h('label', { class: 'field' }, h('span', null, 'Endpoint URL'), baseInput),
        h('label', { class: 'field' }, h('span', null, 'API key'), apiKeyInput),
      ),
      h('div', null, h('button', { class: 'btn btn-primary', type: 'submit', 'data-write': true }, icon('plus'), 'Save & catalogue models'), ' ', keyStatus),
    );

    const status = h('div', { role: 'status', class: 'hint' });
    const form = h(
      'form',
      {
        class: 'card card-pad',
        onsubmit: async (e) => {
          e.preventDefault();
          const f = new FormData(form);
          const body = { provider: String(f.get('provider')).trim(), model: String(f.get('model')).trim() };
          const id = String(f.get('id') || '').trim();
          if (id) body.id = id;
          const roles = ROLES.filter((r) => f.get(`role-${r}`));
          if (roles.length) body.roles = roles;
          status.textContent = 'Importing from the catalog…';
          try {
            const r = await post('/v1/models/import', body);
            status.textContent = `Saved ${r.model.id}.${r.proposal_id ? ' Drafted use cases are waiting in Proposals.' : ''}`;
            form.reset();
            renderModelList();
            renderProposals();
          } catch (err) {
            status.textContent = describe(err);
          }
        },
      },
      h(
        'div',
        { class: 'row-form' },
        h(
          'label',
          { class: 'field' },
          h('span', null, 'Provider'),
          apiProviders.length
            ? h('select', { class: 'select', name: 'provider', required: true }, apiProviders.map((p) => h('option', { value: p.id }, `${p.id} (${p.kind})`)))
            : h('input', { class: 'input', name: 'provider', required: true, placeholder: 'openrouter' }),
        ),
        h('label', { class: 'field' }, h('span', null, 'Provider’s model name'), h('input', { class: 'input mono', name: 'model', required: true, placeholder: 'anthropic/claude-sonnet-4' })),
        h('label', { class: 'field' }, h('span', null, 'Registry id (optional)'), h('input', { class: 'input', name: 'id', placeholder: 'sonnet' })),
      ),
      h(
        'fieldset',
        { class: 'row-form plain' },
        h('legend', { class: 'field-label' }, 'Default for (optional)'),
        ROLES.map((r) => h('label', { class: 'check' }, h('input', { type: 'checkbox', name: `role-${r}` }), r)),
      ),
      h('div', null, h('button', { class: 'btn btn-primary', type: 'submit', 'data-write': true }, 'Import'), ' ', status),
    );
    setChildren(
      slots.import,
      head('m-add-key', 'Add API key'),
      h('p', { class: 'section-note' }, 'Pick a provider or enter a custom OpenAI-compatible endpoint and paste your key. Grouper automatically catalogues all chat models and prices found at that endpoint.'),
      keyForm,
      head('m-import', 'Import a single model'),
      h('p', { class: 'section-note' }, 'Optional: manually import a single model from OpenRouter and draft use cases.'),
      form,
    );
  }

  const narrowMq = matchMedia('(max-width: 760px)');
  const onNarrow = () => {
    if (!signal.aborted) renderModelList();
  };
  narrowMq.addEventListener('change', onNarrow);
  renderProposals();
  renderModelList();
  renderStats();
  renderRules();
  renderImport();
  return () => {
    narrowMq.removeEventListener('change', onNarrow);
    aborter.abort();
    unguard();
  };
}
