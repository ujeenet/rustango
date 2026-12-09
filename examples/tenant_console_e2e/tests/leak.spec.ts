// The leak check itself: it must flag real leaks even for a common-word password.
import { expect, test } from '@playwright/test';
import { passwordLeaks } from './leak';

const page = (body: string) => `<html><body><h1>rustango console</h1>${body}</body></html>`;
const clean = page('<p>saved</p>');

test('a common-word password on every page is not a leak', () => {
  expect(passwordLeaks(clean, 'rustango', clean)).toEqual([]);
});

test('a URL with the password is a leak, even for a common word', () => {
  const html = page('<code>postgres://rustango:rustango@db:5432/x</code>');
  expect(passwordLeaks(html, 'rustango', clean)).not.toEqual([]);
});

test('an input value holding the password is a leak, escaped or not', () => {
  const input = (v: string) => page(`<input name="admin_password" value="${v}">`);
  expect(passwordLeaks(input('rustango'), 'rustango', clean)).not.toEqual([]);
  expect(passwordLeaks(input('p&amp;ss&quot;'), 'p&ss"', clean)).not.toEqual([]);
});

test('a distinctive password anywhere is a leak', () => {
  expect(passwordLeaks(page('<p>pw is Zx9-unique</p>'), 'Zx9-unique', clean)).toEqual(['bare password']);
});
