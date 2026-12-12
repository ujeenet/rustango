// Finds a database password in page HTML. A password that is a common word
// ("rustango") is on every page, so only its credential forms can be tested
// then: `:<pw>@` in a URL and an input's `value`.
const escapeHtml = (s: string) =>
  s.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;').replace(/'/g, '&#39;');

/** The credential forms of `pw` found in `html`. */
export function credentialLeaks(html: string, pw: string): string[] {
  if (!pw) return [];
  const spellings = [pw, encodeURIComponent(pw), escapeHtml(pw)];
  const forms = spellings.flatMap((p) => [`:${p}@`, `value="${p}"`, `value='${p}'`]);
  return [...new Set(forms)].filter((f) => html.includes(f));
}

/** Leaks of `pw`: any appearance, unless `baseline` (a page that cannot hold it) already shows the word. */
export function passwordLeaks(html: string, pw: string, baseline: string): string[] {
  if (!pw) return [];
  const common = baseline.includes(pw);
  return [...credentialLeaks(html, pw), ...(!common && html.includes(pw) ? ['bare password'] : [])];
}
