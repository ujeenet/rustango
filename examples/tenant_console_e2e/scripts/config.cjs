// One source of settings for the app script and the specs, read from env.
const os = require('node:os');
const path = require('node:path');

const backend = process.env.TENANT_E2E_BACKEND ?? 'sqlite';
if (!['postgres', 'mysql', 'sqlite'].includes(backend)) {
  throw new Error(`TENANT_E2E_BACKEND must be postgres, mysql or sqlite, got ${backend}`);
}
const workdir = path.resolve(
  process.env.TENANT_E2E_WORKDIR ?? path.join(os.tmpdir(), `rustango-tenant-e2e-${backend}`),
);
const port = process.env.TENANT_E2E_PORT ?? '8766';

// The admin login a saved server uses (PG superuser, MySQL root). The
// password should be distinctive: the specs assert it never reaches a page.
const server =
  backend === 'sqlite'
    ? { dir: path.join(workdir, 'tenants') }
    : {
        host: process.env.TENANT_E2E_DB_HOST ?? '127.0.0.1',
        port: process.env.TENANT_E2E_DB_PORT ?? (backend === 'postgres' ? '5432' : '3306'),
        user: process.env.TENANT_E2E_DB_USER ?? (backend === 'postgres' ? 'rustango' : 'root'),
        password: process.env.TENANT_E2E_DB_PASSWORD ?? '',
      };

const appName = 'tenant_e2e_app';
const targetDir = path.resolve(process.env.CARGO_TARGET_DIR ?? path.join(workdir, 'target'));
const registryUrl =
  process.env.DATABASE_URL ||
  (backend === 'sqlite' ? `sqlite://${path.join(workdir, 'registry.db')}?mode=rwc` : '');
// Test-only sealing key (48 random bytes, base64).
const secretKey = 'pL0dSx3m8v2QeV7c1nH5tK9yB4wZ6rJ0aF2gU8iO3sD7lM1qX5eC9vT4bN6hY0kR';

/** The env the app runs with: its server and its CLI commands alike. */
function appEnv() {
  if (!registryUrl) throw new Error('DATABASE_URL (the registry) is required for ' + backend);
  return {
    ...process.env,
    DATABASE_URL: registryUrl,
    RUSTANGO_BIND: `127.0.0.1:${port}`,
    RUSTANGO_APEX_DOMAIN: 'localhost',
    RUSTANGO_SECRET_KEY: secretKey,
    RUSTANGO_ENV: 'dev',
    // Shared SSO's one callback host, and loopback egress for the stub IdP.
    RUSTANGO_SSO_CENTRAL_HOST: `sso.localhost:${port}`,
    RUSTANGO_OUTBOUND_ALLOW: '127.0.0.1',
    RUSTANGO_TENANT_OUTBOUND_ALLOW: '127.0.0.1',
    RUST_LOG: process.env.RUST_LOG ?? 'info,sqlx=warn',
  };
}

module.exports = {
  backend,
  workdir,
  port,
  appName,
  appDir: path.join(workdir, appName),
  appBin: path.join(targetDir, 'debug', appName),
  appEnv,
  targetDir,
  registryUrl,
  server,
  operator: { username: 'e2e-operator', password: 'E2e-operator-pass-1234!' },
  secretKey,
  apexBase: `http://localhost:${port}`,
  tenantBase: (slug) => `http://${slug}.localhost:${port}`,
  centralHost: `sso.localhost:${port}`,
  stateFile: path.join(workdir, 'journey.json'),
};
