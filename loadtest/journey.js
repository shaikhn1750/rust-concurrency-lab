/**
 * journey.js: what ONE user of the feed API does. hold.js and staircase.js import it.
 *
 * It mirrors the Million Users Challenge's own load generator (bench/mload/main.go, run with
 * -think-scale 2.5 -gzip), step for step; see PROFILE.md:
 *   GET /feed -> read 3-7 s -> GET /posts/:id (picked from that feed) -> read 3-8 s
 *   -> like it (15 %) -> write a post (2 %) -> idle 5-15 s -> repeat      (every pause x THINK_SCALE)
 * Profile: ~0.042 req/s per user, 92 % reads / 8 % writes.
 *
 * Env:
 *   BASE_URL     first server address (hold.js / staircase.js require it), e.g. http://127.0.0.1:3900
 *   BASE_URLS    optional comma list of every address; users are spread over them by VU number, like mload
 *                spreads users over ports. Default: BASE_URL only.
 *   TOKENS_FILE  absolute path to seed/tokens.json (test users with pre-signed JWTs; never real accounts)
 *   THINK_SCALE  multiplies every pause (default 2.5, the challenge's scoring setting)
 *   LG_INDEX / TOKEN_STRIDE  so several load generators use different test users
 */
import http from 'k6/http';
import { check } from 'k6';
import { SharedArray } from 'k6/data';
import { env, envNum, think } from './lib.js';

const BASES = env('BASE_URLS', env('BASE_URL', '')).split(',').map((s) => s.trim().replace(/\/$/, '')).filter(Boolean);
const S = envNum('THINK_SCALE', 2.5);

export const ENDPOINTS = ['GET /feed', 'GET /posts/:id', 'POST /posts/:id/like', 'POST /posts'];

// [{id, username, token}] for the seed's 20,000 test users.
const tokens = new SharedArray('tokens', () => {
  const file = env('TOKENS_FILE', '');
  if (!file) throw new Error('set TOKENS_FILE to the absolute path of seed/tokens.json');
  return JSON.parse(open(file));
});

// One user = one VU: its server address and test account stay the same for the whole run.
function me() {
  const n = __VU - 1 + envNum('LG_INDEX', 0) * envNum('TOKEN_STRIDE', 1000000);
  return { base: BASES[n % BASES.length], acct: tokens[n % tokens.length] };
}

const GZIP = { 'Accept-Encoding': 'gzip' }; // like a browser (and mload -gzip); k6 decompresses the feed for us

function authed(acct, name, extra) {
  return { headers: Object.assign({ Authorization: `Bearer ${acct.token}` }, GZIP, extra || {}), tags: { name } };
}

// Expected statuses: a like is 201 the first time and 200 on a repeat (already liked).
const LIKE_OK = http.expectedStatuses(200, 201);

export function setup() {
  for (const base of BASES) {
    const res = http.get(`${base}/health`);
    if (res.status !== 200) throw new Error(`${base}/health returned ${res.status}; is the server up on that port?`);
  }
  return {};
}

export default function () {
  const { base, acct } = me();
  if (__ITER === 0) think(0, 5); // mload: 0-5 s before the first request, not scaled

  // 1. The feed. Its body is needed: the post to open comes from it.
  const feed = http.get(`${base}/feed`, { headers: GZIP, tags: { name: 'GET /feed' } });
  const ids = feed.status === 200 ? feed.json('posts.#.id') : null;
  check(feed, { 'feed 200': (r) => r.status === 200, 'feed has posts': () => Array.isArray(ids) && ids.length > 0 });
  if (!Array.isArray(ids) || ids.length === 0) {
    think(3 * S, 7 * S); // mload: on a failed feed, wait and try the feed again
    return;
  }
  const id = ids[Math.floor(Math.random() * ids.length)];
  think(3 * S, 7 * S);

  // 2. Open that post.
  const post = http.get(`${base}/posts/${id}`, { headers: GZIP, tags: { name: 'GET /posts/:id' }, responseType: 'none' });
  check(post, { 'post 200': (r) => r.status === 200 });
  think(3 * S, 8 * S);

  // 3. Like it (15 %).
  if (Math.random() < 0.15) {
    const p = authed(acct, 'POST /posts/:id/like');
    p.responseType = 'none';
    p.responseCallback = LIKE_OK;
    const like = http.post(`${base}/posts/${id}/like`, null, p);
    check(like, { 'like 200/201': (r) => r.status === 200 || r.status === 201 });
  }

  // 4. Write a post (2 %), with the same body shape as mload.
  if (Math.random() < 0.02) {
    const body = JSON.stringify({ body: `${acct.username} says hi at ${new Date().toISOString()} (VU ${__VU}, iter ${__ITER})` });
    const p = authed(acct, 'POST /posts', { 'Content-Type': 'application/json' });
    p.responseType = 'none';
    const res = http.post(`${base}/posts`, body, p);
    check(res, { 'post created 201': (r) => r.status === 201 });
  }

  // 5. Idle before the next visit.
  think(5 * S, 15 * S);
}
