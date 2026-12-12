// Item detail: state and actions, what it waits on, its stages, cost,
// pull request, artifacts and reports.
import { h } from '../../ui/dom.js';
import { icon } from '../../ui/icons.js';
import { screenHeader, section, card, row, chip, emptyState, errorNote, loadErrorNotes, skeletonRows } from '../../ui/components.js';
import { stateLook, usd, priorityLabel, dateTime, shortId, safeHttpUrl, isTerminal, waitsOnOperator, prUrlOf, namesItem } from '../../core/format.js';
import { renderMarkdown, clampedMarkdown } from '../../ui/markdown.js';
import { stagesTimeline } from './stages.js';
import { artifactsSection } from './artifacts.js';
import { itemActions } from './actions.js';
import { itemPanels } from './graphs.js';
import { deliverySection } from './relationships.js';
import { pollStatus } from '../../core/live-query.js';

const BRIEF_CLAMP_CHARS = 360;
const FOLLOW_COALESCE_MS = 350;
const POLL_RUNNING_MS = 15_000;
const SHARED_LOADS = ['status', 'repos', 'summaries'];
const REVIEW_LABEL = { strict: 'Strict', standard: 'Standard', none: 'None' };
const GATE_SUBJECT = { proposal: 'Proposal', report: 'Report' };
const GATE_LOOK = {
  approve: { label: 'Approved', tone: 'green' }, reject: { label: 'Rejected', tone: 'red' },
  revise: { label: 'Revise', tone: 'amber' }, waiting: { label: 'Waiting on you', tone: 'amber' },
  withdrawn: { label: 'Withdrawn', tone: 'muted' },
};

export function mountItem(view, ctx) {
  const id = ctx.route.param;
  const back = { label: 'Back to queue', text: 'Queue', onClick: () => ctx.router.back('#/queue') };
  if (!/^qi_[A-Za-z0-9]+$/.test(id ?? '')) {
    view.append(screenHeader({ title: 'Item', back }), emptyState({ title: 'Not an item', text: 'That link does not name a queue item.' }));
    return () => {};
  }
  const content = h('div', { class: 'item-detail' }, skeletonRows(5));
  view.append(screenHeader({ title: 'Item', back }), content);
  const panels = itemPanels(ctx, id);
  let detail = null;
  let drawn = null;
  let artifacts = null;
  let artifactsAt = null;
  const render = () => {
    const state = ctx.store.get();
    const finished = detail.stages.filter((s) => s.state?.state !== 'running' && s.state?.state !== 'spawning').length;
    if (artifactsAt !== finished) {
      artifacts = artifactsSection(ctx, id);
      artifactsAt = finished;
    }
    drawn = shownFromStore(state, id, detail);
    view.querySelector('.screen-title').textContent = detail.item.title;
    panels.update(detail);
    const heading = renderDetail(ctx, detail, state, { reload: loader.reload, artifacts, panels }).filter(Boolean);
    for (const child of [...content.children]) if (child !== panels.element) child.remove();
    content.prepend(...heading);
    if (!panels.element.isConnected) content.append(panels.element);
  };
  const loader = itemLoader(ctx, id, (fresh) => { detail = fresh; render(); }, (err) => {
    content.replaceChildren(err.code === 'not_found'
      ? emptyState({ title: 'Item not found', text: 'It may have been removed from the queue.', iconName: 'queue' })
      : errorNote(err, () => loader.reload()));
  });
  const unfollow = followItem(ctx, id, () => detail, () => loader.reload(true));
  const offReports = ctx.store.watch((s) => shownFromStore(s, id, detail),
    (shown) => detail && !loader.failed && !sameValues(shown, drawn) && render());
  // The repository and pipeline pause actions follow a CLI pause too.
  const stopPoll = pollStatus(ctx);
  loader.reload();
  return () => { loader.destroy(); unfollow(); offReports(); stopPoll(); panels.destroy(); };
}

function itemLoader(ctx, id, receive, reject) {
  if (!id || typeof receive !== 'function' || typeof reject !== 'function') throw new TypeError('An item loader needs its item and receivers');
  let alive = true;
  let ticket = 0;
  let previous = null;
  let failed = false;
  return {
    async reload(quiet = false) {
      const current = ++ticket;
      try {
        const data = await ctx.cmds.item(id);
        if (!alive || current !== ticket) return;
        if (data.item.id !== id || !Array.isArray(data.stages)) throw new TypeError('Item detail does not match its request');
        const signature = JSON.stringify(data);
        const unchanged = quiet && !failed && signature === previous;
        previous = signature;
        failed = false;
        if (!unchanged) receive(data);
      } catch (error) {
        if (!alive || current !== ticket) return;
        failed = true;
        reject(error);
      }
    },
    destroy() { alive = false; },
    get failed() { return failed; },
  };
}

// Stages settle and gates open without touching the item itself, so the
// detail reloads on feed entries and changes about it and, while it runs, on a timer.
function followItem(ctx, id, current, refresh) {
  if (typeof refresh !== 'function' || typeof current !== 'function') throw new TypeError('followItem needs the detail and its refresh');
  let timer = null;
  // Coalesce without postponing, so a steady stream of events still reloads.
  const soon = () => {
    if (timer !== null) return;
    timer = setTimeout(() => { timer = null; if (current()) refresh(); }, FOLLOW_COALESCE_MS);
  };
  const offFeed = ctx.feed.subscribe((fresh) => fresh.some((entry) => namesItem(entry, id)) && soon());
  const offChanges = ctx.changes.subscribe((change) => change.item === id && soon());
  const offSummary = ctx.store.watch((s) => summaryOf(s, id)?.updated_at, (updated) => {
    if (current() && updated && updated !== current().item.updated_at) soon();
  });
  const poll = setInterval(() => {
    const detail = current();
    const watching = document.visibilityState === 'visible' && ctx.store.get().connection.state === 'open';
    if (detail && watching && !isTerminal(detail.item)) refresh();
  }, POLL_RUNNING_MS);
  return () => { clearTimeout(timer); clearInterval(poll); offFeed(); offChanges(); offSummary(); };
}

// What the detail shows from the store, as values: a refreshed but equal
// status or report list must not redraw the page.
function shownFromStore(state, id, detail) {
  if (typeof id !== 'string') throw new TypeError('an item id names the item');
  const pause = state.status?.pause;
  const reports = (state.reports ?? []).filter((r) => r.item === id);
  const summary = summaryOf(state, id);
  return [
    detail ? state.repos?.find((r) => r.id === detail.item.repo)?.name ?? null : null,
    summary?.switched_to ?? null,
    summary?.pr_url ?? null,
    JSON.stringify(reports),
    state.errors.reports ?? null,
    ...SHARED_LOADS.map((name) => state.errors[name] ?? null),
    Boolean(detail && pause?.repos.includes(detail.item.repo)),
    Boolean(detail && pause?.pipelines.includes(detail.item.pipeline)),
  ];
}

function sameValues(a, b) {
  return Array.isArray(a) && Array.isArray(b) && a.length === b.length && a.every((v, i) => v === b[i]);
}

function summaryOf(state, id) {
  return state.summaries?.find((s) => s.id === id) ?? null;
}

function renderDetail(ctx, detail, state, { reload, artifacts, panels }) {
  const item = detail.item;
  const summary = summaryOf(state, item.id);
  const repoName = state.repos?.find((r) => r.id === item.repo)?.name ?? null;
  const look = stateLook({ ...item, waiting_on: detail.waiting_on, waiting_reason: detail.waiting_reason });
  panels.details.replaceChildren(...[
    section('Details', detailsCard(detail, summary)),
    keptServicesSection(detail),
    section('Brief', briefCard(item.brief)),
    section('Stages', stagesTimeline(detail)),
    gatesSection(detail),
    deliverySection(detail),
    section('Artifacts', artifacts),
    reportsSection(ctx, state, item.id)
  ].filter(Boolean));
  return [
    ...loadErrorNotes(state.errors, SHARED_LOADS, ctx.refresh.one),
    h('div', { class: 'item-hero' },
      chip(look, 'chip-large'),
      h('p', { class: 'item-hero-meta', text: [repoName ?? 'no repository', summary?.switched_to ?? item.pipeline, shortId(item.id)].join(' · ') })),
    designEntry(ctx, detail),
    outcomeCallout(detail, ctx.canOperate),
    itemActions(ctx, detail, { reload, repoName }),
  ];
}

// A live design item shows a Design chip and a way into its screen, where the host serves design sessions.
function designEntry(ctx, detail) {
  if (!ctx.store.get().designEnabled || !detail.stages?.some((s) => s.stage_id === 'design')) return null;
  return h('div', { class: 'item-design' }, chip({ label: 'Design', tone: 'accent' }),
    h('a', { class: 'button button-plain button-small', href: `#/design/${detail.item.id}` }, 'Open design'));
}

function outcomeCallout(detail, canOperate) {
  const { item, waiting_on: waitingOn, waiting_reason: reason } = detail;
  const state = item.state;
  if (state.state === 'failed') return callout('red', 'Failed', state.error);
  if (state.state === 'succeeded') return callout('green', 'Done', state.summary);
  if (state.state === 'cancelled') return callout('muted', 'Cancelled', state.reason ?? 'Cancelled by the operator.');
  if (state.state === 'blocked') return callout('amber', 'Blocked', state.reason);
  if (waitingOn) {
    const inbox = waitingOn.question ? h('a', { class: 'link-button', href: '#/inbox' }, canOperate ? 'Answer in Inbox' : 'View in Inbox') : null;
    return callout('amber', `Waiting on you · ${waitingOn.subject}`, waitingOn.prompt, inbox);
  }
  if (reason && !isTerminal(item)) return callout(waitsOnOperator({ ...item, waiting_reason: reason }) ? 'amber' : 'neutral', 'Waiting', reason.message);
  return null;
}

function callout(tone, title, text, extra = null) {
  return h('div', { class: ['callout', `callout-${tone}`], role: 'note' },
    h('p', { class: 'callout-title', text: title }),
    text ? renderMarkdown(text, { className: 'callout-text' }) : null, extra);
}

function detailsCard(detail, summary) {
  const item = detail.item;
  const pr = safeHttpUrl(prUrlOf(detail) ?? summary?.pr_url);
  return card(
    row('Priority', priorityLabel(item.priority)),
    row('Review', REVIEW_LABEL[item.autonomy?.review] ?? 'Default'),
    row('Total cost', usd(detail.spent_usd)),
    item.budget_usd ? row('Budget', usd(item.budget_usd)) : null,
    row('Created', dateTime(item.created_at)),
    row('Updated', dateTime(item.updated_at)),
    item.dependencies?.length ? row('Depends on', h('span', { class: 'row-value' },
      item.dependencies.map((dep) => h('a', { class: 'dep-link', href: `#/item/${dep}`, text: shortId(dep) })))) : null,
    pr ? row('Pull request', h('a', { class: 'row-value link', href: pr, target: '_blank', rel: 'noopener noreferrer' },
      'Open', icon('external', { size: 16 }))) : null);
}

function briefCard(brief) {
  return card(clampedMarkdown(brief ?? '', { limit: BRIEF_CLAMP_CHARS, more: 'Show full brief', className: 'brief' }));
}

function keptServicesSection(detail) {
  const services = detail.runs.flatMap((run) => run.kept_services ?? []);
  if (services.length === 0) return null;
  return section('Services kept at settlement', card(
    ...services.map((service) => row(service.name, `PID ${service.pid}`)),
    h('div', { class: 'card-foot', text: 'Verify the PID on the host before stopping the service.' })));
}

function gatesSection(detail) {
  if (!detail.gates?.length) return null;
  return section('Gates', card(...detail.gates.map((gate) => {
    const decision = gate.decision?.decision ?? (gate.withdrawn ? 'withdrawn' : 'waiting');
    const look = GATE_LOOK[decision] ?? { label: decision, tone: 'muted' };
    return row(`${GATE_SUBJECT[gate.subject] ?? gate.subject} · ${gate.stage_id}`, chip(look));
  })));
}

function reportsSection(ctx, state, itemId) {
  if (state.errors.reports) {
    return section('Reports', card(errorNote(state.errors.reports, () => ctx.refresh.one('reports'))));
  }
  const mine = (state.reports ?? []).filter((r) => r.item === itemId);
  if (mine.length === 0) return null;
  return section('Reports', card(...mine.map((report) => {
    const url = safeHttpUrl(report.location);
    const value = url
      ? h('a', { class: 'row-value link', href: url, target: '_blank', rel: 'noopener noreferrer' }, 'Open', icon('external', { size: 16 }))
      : h('span', { class: 'row-value', text: report.state });
    return row(report.title, value);
  })));
}
