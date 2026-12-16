// Shared SSO through the central callback host: the operator adds a shared
// provider with "Central callback" ticked, and a tenant user signs in to the
// tenant admin through `sso.localhost`, which is the only redirect URI the IdP sees.
import { spawnSync } from 'node:child_process';
import path from 'node:path';
import { expect, test, type Page } from '@playwright/test';
import cfg from '../scripts/config.cjs';
import * as db from './db';
import { startIdp } from './oidc_stub';

function cli(args: string[]) {
  const r = spawnSync(cfg.appBin, args, { cwd: cfg.appDir, env: cfg.appEnv(), encoding: 'utf8' });
  expect(r.status, `${args.join(' ')}\n${r.stdout}${r.stderr}`).toBe(0);
}

function databaseUrl(name: string): string {
  if (cfg.backend === 'sqlite') return `sqlite://${path.join(cfg.server.dir, `${name}.db`)}?mode=rwc`;
  const s = cfg.server as { host: string; port: string; user: string; password: string };
  const auth = `${encodeURIComponent(s.user)}:${encodeURIComponent(s.password)}`;
  return `${cfg.backend}://${auth}@${s.host}:${s.port}/${name}`;
}

async function operatorSignIn(page: Page) {
  await page.goto('/login');
  await page.getByLabel('Username').fill(cfg.operator.username);
  await page.getByLabel('Password', { exact: true }).fill(cfg.operator.password);
  await page.getByRole('button', { name: 'Sign in' }).click();
  await expect(page.getByRole('button', { name: 'Sign out' })).toBeVisible();
}

test('a tenant user signs in through the central SSO host, once', async ({ page, browser }) => {
  const idp = await startIdp();
  const run = Date.now().toString(36);
  const slug = `sso-${run}`;
  const dbName = `sso_${run}`;
  const provider = `corp-${run}`;
  const tenantBase = cfg.tenantBase(slug);
  try {
    await db.createDatabase(dbName);
    cli(['create-tenant', slug, '--database-url', databaseUrl(dbName), '--host-pattern', `${slug}.localhost`]);
    cli(['create-user', slug, 'ann', '--email', 'ann@corp.test', '--generate']);
    // A tenant's first user is a superuser, and SSO never links one by email.
    cli(['set-superuser', slug, 'ann', '--off']);

    await operatorSignIn(page);
    await page.goto('/sso-shared');
    await page.locator('#sso_slug').fill(provider);
    await page.locator('#sso_label').fill('Sign in with Corp');
    await page.locator('#sso_kind').selectOption('oidc');
    await page.locator('#sso_issuer_url').fill(idp.issuer);
    await page.locator('#sso_client_id').fill('cid');
    await page.locator('#sso_client_secret').fill('s3cret');
    await page.locator('#sso_pages').fill('tenant_admin');
    await page.locator('#sso_allow_email_link').check();
    await page.locator('#sso_central_callback').check();
    await page.getByRole('button', { name: 'Add provider' }).click();
    await expect(page.locator('tr.sso-row').filter({ hasText: provider })).toBeVisible();
    // The IdP needs one redirect URI, on the central host.
    const callback = `http://${cfg.centralHost}/sso/${provider}/callback`;
    await expect(page.locator('tr.sso-callback-row').filter({ hasText: provider })).toContainText(callback);

    // A fresh browser on the tenant host.
    const tenant = await (await browser.newContext()).newPage();
    const handoffs: string[] = [];
    tenant.on('request', (r) => {
      if (r.url().includes('/handoff?t=')) handoffs.push(r.url());
    });
    idp.signInAs('sub-ann', 'ann@corp.test');
    const names = async () => (await tenant.context().cookies(tenantBase)).map((c) => c.name);

    // The button: ann has no admin access, so the console rule refuses her.
    await tenant.goto(`${tenantBase}/login`);
    await tenant.getByRole('link', { name: 'Sign in with Corp' }).click();
    await tenant.waitForURL((u) => u.origin === tenantBase && !u.pathname.includes('/sso/'));
    expect(tenant.url()).toContain('sso_error=no_access');
    await expect(tenant.getByText('Your account has no access to the admin.')).toBeVisible();
    expect(await names()).not.toContain('rustango_tenant_session');

    // Landing on an app page needs no console access: she gets a session.
    await tenant.goto(`${tenantBase}/login/sso/${provider}?next=/`);
    await tenant.waitForURL((u) => u.origin === tenantBase && !u.pathname.includes('/sso/'));
    expect(tenant.url()).not.toContain('sso_error');
    expect(await names()).toContain('rustango_tenant_session');
    expect(await names()).not.toContain('rustango_sso_bind');
    expect(idp.redirects).toEqual([callback, callback]);
    expect(handoffs).toHaveLength(2);

    // A replayed hand-back is refused, here and in another browser.
    await tenant.goto(handoffs[1]);
    expect(tenant.url()).toContain('sso_error=');
    const other = await (await browser.newContext()).newPage();
    await other.goto(handoffs[1]);
    expect(other.url()).toContain('sso_error=');
    expect((await other.context().cookies(tenantBase)).map((c) => c.name)).not.toContain(
      'rustango_tenant_session',
    );

    // A forged start token is a dead end on the central host.
    const central = await other.goto(`http://${cfg.centralHost}/sso/${provider}/start?t=forged`);
    expect(central?.status()).toBe(400);
  } finally {
    await idp.close();
    // The tenant sits on the saved server's host; a later spec removes that server.
    spawnSync(cfg.appBin, ['purge-tenant', slug, '--confirm', slug, '--purge-database'], {
      cwd: cfg.appDir,
      env: cfg.appEnv(),
      encoding: 'utf8',
    });
    await db.dropDatabase(dbName);
  }
});
