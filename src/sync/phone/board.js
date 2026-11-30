'use strict';

const login = document.querySelector('#login');
const token = document.querySelector('#token');
const signOut = document.querySelector('#sign-out');
const message = document.querySelector('#message');
const sections = document.querySelector('#sections');
let session;

function element(tag, text) {
  const node = document.createElement(tag);
  if (text != null) node.textContent = text;
  return node;
}

function detailList(parent, label, lines) {
  if (!lines?.length) return;
  const list = element('ul');
  for (const line of lines) list.append(element('li', line));
  parent.append(element('h3', label), list);
}

function render(board, elapsed = 0) {
  const open = new Set([...sections.querySelectorAll('details[open]')].map(row => row.dataset.task));
  const focused = document.activeElement?.parentElement?.dataset.task;
  const replacement = document.createDocumentFragment();
  let restoreFocus;
  for (const {name, tasks} of board.sections) {
    if (!tasks.length) continue;
    const section = element('section');
    section.append(element('h2', `${name} (${tasks.length})`));
    for (const task of tasks) {
      const row = element('details');
      row.dataset.task = task.id;
      row.open = open.has(task.id);
      const stale = task.stale_claim || (task.stale_claim_in_ms != null && task.stale_claim_in_ms <= elapsed);
      const summary = element('summary', `T${task.number} ${task.title}${stale ? ' · Stale claim' : ''}`);
      if (focused === task.id) restoreFocus = summary;
      const details = element('div');
      details.className = 'task-content';
      const meta = [task.status, task.project ?? 'Desk', task.assignee && `@${task.assignee}`,
        task.thread, task.due && `Due ${task.due}`].filter(Boolean);
      details.append(element('p', meta.join(' · ')));
      if (task.notes) details.append(element('p', task.notes));
      if (task.block) {
        for (const text of [task.block.why, task.block.needs, task.block.done, task.block.next]) {
          if (text) details.append(element('p', text));
        }
        detailList(details, 'Response options', task.block.options);
        detailList(details, 'Review checks',
          task.block.checks?.map(check => `${check.state ?? 'open'} · ${check.text}`));
      }
      detailList(details, 'Steps', task.steps?.map(step => `${step.done ? '✓' : '○'} ${step.text}`));
      row.append(summary, details);
      section.append(row);
    }
    replacement.append(section);
  }
  if (!replacement.childNodes.length) replacement.append(element('p', 'No tasks yet.'));
  sections.replaceChildren(replacement);
  restoreFocus?.focus({preventScroll: true});
}

async function request(current, path, signal) {
  const response = await fetch(path, {headers: current.headers, signal, cache: 'no-store', redirect: 'error'});
  if (response.status === 401 || response.status === 403) {
    const error = new Error(response.status === 401 ? 'That token was not accepted.' : 'Use a read-only token for the phone board.');
    error.signInAgain = true;
    throw error;
  }
  if (!response.ok) throw new Error(`Server returned HTTP ${response.status}.`);
  return response;
}

async function refresh(current, minimum = 0) {
  const signal = AbortSignal.any([current.stop.signal, AbortSignal.timeout(15000)]);
  const response = await request(current, '/phone/snapshot', signal);
  const board = await response.json();
  if (!Number.isSafeInteger(board.seq) || board.seq < Math.max(current.cursor, minimum)) {
    throw new Error('The server returned an older board.');
  }
  if (current !== session) return;
  const loaded = performance.now();
  const deadlines = board.sections.flatMap(section => section.tasks)
    .map(task => task.stale_claim_in_ms).filter(ms => Number.isFinite(ms) && ms > 0)
    .sort((a, b) => a - b);
  clearTimeout(current.staleTimer);
  const redraw = () => {
    if (current !== session) return;
    const elapsed = performance.now() - loaded;
    render(board, elapsed);
    const next = deadlines.find(ms => ms > elapsed);
    if (next !== undefined) current.staleTimer = setTimeout(redraw, Math.min(next - elapsed, 2147483647));
  };
  redraw();
  current.cursor = board.seq;
  login.hidden = true;
  signOut.hidden = false;
  sections.hidden = false;
  message.textContent = 'Live · read only';
}

async function subscribe(current) {
  const watchdog = new AbortController();
  let timer;
  const reset = () => {
    clearTimeout(timer);
    timer = setTimeout(() => watchdog.abort(), 35000);
  };
  reset();
  const signal = AbortSignal.any([current.stop.signal, watchdog.signal]);
  try {
    const response = await request(current, `/events?after=${current.cursor}`, signal);
    if (response.headers.get('Content-Type') !== 'text/event-stream') throw new Error('Invalid event stream.');
    if (current === session) message.textContent = 'Live · read only';
    const reader = response.body.pipeThrough(new TextDecoderStream()).getReader();
    let pending = '';
    try {
      while (current === session) {
        const {value, done} = await reader.read();
        if (done) break;
        reset();
        pending += value;
        for (let end; (end = pending.indexOf('\n\n')) !== -1;) {
          const frame = pending.slice(0, end);
          pending = pending.slice(end + 2);
          if (frame.startsWith(':')) continue;
          const match = /^id: (\d+)\nevent: cursor\ndata: \1$/.exec(frame);
          const seq = Number(match?.[1]);
          if (!Number.isSafeInteger(seq)) throw new Error('Invalid event stream.');
          if (seq > current.cursor) await refresh(current, seq);
        }
        if (pending.length > 256) throw new Error('Invalid event stream.');
      }
    } finally {
      await reader.cancel().catch(() => {});
    }
    throw new Error('The event stream ended.');
  } finally {
    clearTimeout(timer);
    watchdog.abort();
  }
}

async function follow(current) {
  while (session === current) {
    try {
      await subscribe(current);
    } catch (error) {
      if (session !== current) return;
      if (error.signInAgain) {
        closeSession(error.message);
        return;
      }
      message.textContent = `${error.message} Reconnecting…`;
      await new Promise(resolve => setTimeout(resolve, 1500));
    }
  }
}

login.addEventListener('submit', async event => {
  event.preventDefault();
  const secret = token.value.trim();
  token.value = '';
  if (!secret) return;
  if (session) {
    session.stop.abort();
    clearTimeout(session.staleTimer);
  }
  const current = {headers: {'X-Tsk-Protocol': '7', Authorization: `Bearer ${secret}`}, stop: new AbortController(), cursor: 0};
  session = current;
  message.textContent = 'Signing in…';
  try {
    await refresh(current);
    if (current === session) void follow(current);
  } catch (error) {
    if (current !== session) return;
    session = undefined;
    message.textContent = error.message;
    token.focus();
  }
});

function closeSession(reason = '') {
  if (session) {
    session.stop.abort();
    clearTimeout(session.staleTimer);
  }
  session = undefined;
  sections.replaceChildren();
  sections.hidden = true;
  signOut.hidden = true;
  login.hidden = false;
  message.textContent = reason;
  token.focus();
}

signOut.addEventListener('click', () => closeSession());

if (navigator.serviceWorker) navigator.serviceWorker.register('/phone/worker.js', {scope: '/'}).catch(() => {});
