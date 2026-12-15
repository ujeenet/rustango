// A stub OpenID Connect provider on loopback: discovery, authorize (answers at
// once for the set user), token, userinfo and JWKS, with ES256 id_tokens.
import { createServer, type Server } from 'node:http';
import { generateKeyPairSync, randomBytes, sign } from 'node:crypto';
import type { AddressInfo } from 'node:net';

export type Idp = {
  issuer: string;
  /** Every redirect_uri the authorize endpoint was sent. */
  redirects: string[];
  signInAs(sub: string, email: string): void;
  close(): Promise<void>;
};

const b64 = (b: Buffer | string) => Buffer.from(b).toString('base64url');

export async function startIdp(clientId = 'cid'): Promise<Idp> {
  const { privateKey, publicKey } = generateKeyPairSync('ec', { namedCurve: 'P-256' });
  const jwk = { ...publicKey.export({ format: 'jwk' }), kid: 'k1', alg: 'ES256', use: 'sig' };
  let user = { sub: 'nobody', email: 'nobody@example.test' };
  const nonces = new Map<string, string>();
  const redirects: string[] = [];
  let issuer = '';

  const idToken = (nonce: string | undefined) => {
    const now = Math.floor(Date.now() / 1000);
    const claims = { iss: issuer, aud: clientId, iat: now, exp: now + 300, nonce, ...user, email_verified: true };
    const input = `${b64(JSON.stringify({ alg: 'ES256', kid: 'k1' }))}.${b64(JSON.stringify(claims))}`;
    const sig = sign('sha256', Buffer.from(input), { key: privateKey, dsaEncoding: 'ieee-p1363' });
    return `${input}.${b64(sig)}`;
  };

  const json = (res: import('node:http').ServerResponse, body: unknown) => {
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify(body));
  };

  const server: Server = createServer((req, res) => {
    const url = new URL(req.url ?? '/', issuer);
    if (url.pathname === '/.well-known/openid-configuration') {
      return json(res, {
        issuer,
        authorization_endpoint: `${issuer}/auth`,
        token_endpoint: `${issuer}/token`,
        userinfo_endpoint: `${issuer}/userinfo`,
        jwks_uri: `${issuer}/jwks`,
        response_types_supported: ['code'],
        subject_types_supported: ['public'],
        id_token_signing_alg_values_supported: ['ES256'],
      });
    }
    if (url.pathname === '/jwks') return json(res, { keys: [jwk] });
    if (url.pathname === '/userinfo') return json(res, { ...user, email_verified: true });
    if (url.pathname === '/auth') {
      const redirect = url.searchParams.get('redirect_uri') ?? '';
      redirects.push(redirect);
      const code = randomBytes(12).toString('hex');
      nonces.set(code, url.searchParams.get('nonce') ?? '');
      const to = new URL(redirect);
      to.searchParams.set('code', code);
      to.searchParams.set('state', url.searchParams.get('state') ?? '');
      res.writeHead(302, { location: to.toString() });
      return res.end();
    }
    if (url.pathname === '/token' && req.method === 'POST') {
      let body = '';
      req.on('data', (c) => (body += c));
      req.on('end', () => {
        const code = new URLSearchParams(body).get('code') ?? '';
        json(res, { access_token: 'at', token_type: 'Bearer', expires_in: 300, id_token: idToken(nonces.get(code)) });
      });
      return;
    }
    res.writeHead(404);
    res.end();
  });
  await new Promise<void>((ok) => server.listen(0, '127.0.0.1', ok));
  issuer = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
  return {
    issuer,
    redirects,
    signInAs(sub, email) {
      user = { sub, email };
    },
    close: () => new Promise((ok) => server.close(() => ok())),
  };
}
