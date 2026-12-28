// Run with: node --test tests/
import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';

const read = (path) => readFileSync(new URL(`../ui/js/${path}`, import.meta.url), 'utf8');

function loadUtils() {
  const module = { exports: {} };
  vm.runInNewContext(read('utils.js'), { module });
  return module.exports;
}

test('html`` escapes values and keeps nested markup', () => {
  const { html } = loadUtils();
  const title = `<img src=x onerror=alert(1)>"'\`&`;
  assert.equal(
    String(html`<td title="${title}">${title}</td>`),
    '<td title="&lt;img src=x onerror=alert(1)&gt;&quot;&#39;&#96;&amp;">&lt;img src=x onerror=alert(1)&gt;&quot;&#39;&#96;&amp;</td>'
  );
  assert.equal(String(html`<ul>${['<b>', 'c'].map((v) => html`<li>${v}</li>`)}</ul>`), '<ul><li>&lt;b&gt;</li><li>c</li></ul>');
  assert.equal(String(html`${['<b>', ['<i>']]}`), '&lt;b&gt;&lt;i&gt;');
  assert.equal(String(html`${null}|${undefined}|${0}|${false}`), '||0|false');
});

test('an object from a preset cannot pose as markup', () => {
  const { html } = loadUtils();
  const forged = JSON.parse('{"text":"<script>","toString":1}');
  assert.throws(() => String(html`${forged}`), { name: 'TypeError' });
  assert.equal(String(html`${{ text: '<b>' }}`), '[object Object]');
});

class Storage {
  constructor(entries = {}) { this.map = new Map(Object.entries(entries)); }
  getItem(key) { return this.map.has(key) ? this.map.get(key) : null; }
  setItem(key, value) { this.map.set(key, String(value)); }
  removeItem(key) { this.map.delete(key); }
}

function openControlPage({ url = 'http://localhost:8000/control', cookies = {}, local = new Storage(), session = new Storage() } = {}) {
  const jar = new Map(Object.entries(cookies));
  const { hostname, port, pathname, hash } = new URL(url);
  const page = {
    alerts: [],
    jar,
    local,
    session,
    location: { hostname, port, pathname, hash, href: url },
  };
  const sandbox = {
    URLSearchParams, atob, console: { log() {}, warn() {}, error() {} },
    localStorage: local,
    sessionStorage: session,
    location: page.location,
    history: { replaceState(state, title, path) { page.location.hash = ''; page.location.href = path; } },
    alert: (text) => page.alerts.push(text),
    document: {
      documentElement: { lang: 'ko' },
      get cookie() { return [...jar].map(([k, v]) => `${k}=${v}`).join('; '); },
      set cookie(text) {
        const [pair, ...options] = text.split('; ');
        const [name, value] = pair.split('=');
        if (options.includes('max-age=0')) jar.delete(name); else jar.set(name, value);
      },
    },
  };
  sandbox.window = sandbox;
  vm.runInNewContext(read('cloud-auth.js'), sandbox);
  page.auth = sandbox.CloudAuth;
  return page;
}

const pending = (provider, at = Date.now()) => new Storage({ kv_pending_login: JSON.stringify({ provider, at }) });

test('a login that was started in this tab is accepted once', () => {
  const session = pending('github');
  const url = 'http://localhost:8000/control#github_token=mine';
  const page = openControlPage({ url, session });
  assert.deepEqual({ ...page.auth.handleCallback() }, { provider: 'github', token: 'mine' });
  assert.equal(page.local.getItem('kv_github_token'), 'mine');
  assert.equal(page.location.hash, '');
  assert.equal(page.jar.size, 0);

  const again = openControlPage({ url, session });
  assert.equal(again.auth.handleCallback(), null);
  assert.equal(again.local.getItem('kv_github_token'), null);
});

test('google logins are accepted the same way', () => {
  const auth = { access_token: 'a', refresh_token: 'r', email: 'me@example.com' };
  const url = `http://localhost:8000/control#google_token=${encodeURIComponent(btoa(JSON.stringify(auth)))}`;
  const page = openControlPage({ url, session: pending('google') });
  assert.equal(page.auth.handleCallback().auth.access_token, 'a');
  assert.equal(JSON.parse(page.local.getItem('kv_google_auth')).refresh_token, 'r');
});

test('a link that carries a login token is ignored', () => {
  for (const session of [new Storage(), pending('google'), pending('github', Date.now() - 31 * 60 * 1000), new Storage({ kv_pending_login: '{' })]) {
    const page = openControlPage({ url: 'http://localhost:8000/control#github_token=attacker', session });
    assert.equal(page.auth.handleCallback(), null);
    assert.equal(page.local.getItem('kv_github_token'), null);
    assert.equal(page.location.hash, '');
    assert.equal(page.alerts.length, 1);
  }
});

test('opening the page without a token is silent', () => {
  for (const url of ['http://localhost:8000/control', 'http://localhost:8000/control#section']) {
    const page = openControlPage({ url });
    assert.equal(page.auth.handleCallback(), null);
    assert.equal(page.alerts.length, 0);
  }
});

test('old login cookies are moved once and later cookies are only removed', () => {
  const local = new Storage();
  const first = openControlPage({ local, cookies: { kv_github_token: 'gh%2B1', kv_last_provider: 'github', other: 'x' } });
  assert.equal(local.getItem('kv_github_token'), 'gh+1');
  assert.equal(local.getItem('kv_last_provider'), 'github');
  assert.deepEqual([...first.jar.keys()], ['other']);

  local.removeItem('kv_github_token');
  const planted = openControlPage({ local, cookies: { kv_github_token: 'attacker' } });
  assert.equal(local.getItem('kv_github_token'), null);
  assert.equal(planted.jar.size, 0);
});

test('an unreadable cookie does not break the page', () => {
  const page = openControlPage({ cookies: { kv_github_token: '%E0%A4%A' } });
  assert.equal(page.local.getItem('kv_github_token'), null);
  assert.equal(page.jar.size, 0);
});

test('logging in marks this tab and goes to the proxy', async () => {
  for (const provider of ['github', 'google']) {
    const page = openControlPage();
    page.auth.startLogin(provider);
    assert.equal(page.location.href, `https://keyviewer-oauth.rudghrnt.workers.dev/auth/${provider}?port=8000&path=/control`);
    assert.equal(JSON.parse(page.session.getItem('kv_pending_login')).provider, provider);
  }
});

test('logging in from 127.0.0.1 moves to localhost first', () => {
  const page = openControlPage({ url: 'http://127.0.0.1:8000/control' });
  page.auth.startLogin('github');
  assert.equal(page.location.href, 'http://localhost:8000/control');
  assert.equal(page.session.getItem('kv_pending_login'), null);
});

test('logging out removes every stored login', () => {
  const page = openControlPage({ local: new Storage({ kv_github_token: 'a', kv_google_auth: '{}', kv_last_provider: 'github' }) });
  page.auth.clearAuth();
  for (const name of ['kv_github_token', 'kv_google_auth', 'kv_last_provider']) assert.equal(page.local.getItem(name), null);
});
