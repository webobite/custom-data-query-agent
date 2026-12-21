// The repairs view: lists repair incidents and shows each fix's evidence
// chain, from what triggered it to who decided. It only reads; approving or
// rejecting a fix stays with the API and the CLI, where an admin key is used.
//
// Everything from the server is put on the page with textContent, never as
// HTML, so text in an incident cannot run as code. The page's CSP allows
// scripts from this origin only.
"use strict";

const TOKEN = "cdq.token";
const PKCE = "cdq.pkce";
let config = { oidc: null };

const $ = (id) => document.getElementById(id);

function el(tag, attrs, ...children) {
  const node = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (k === "class") node.className = v;
    else node.setAttribute(k, v);
  }
  for (const c of children) {
    if (c === null || c === undefined || c === "") continue;
    node.append(c instanceof Node ? c : document.createTextNode(String(c)));
  }
  return node;
}

function showError(message) {
  const box = $("error");
  box.textContent = message || "";
  box.hidden = !message;
}

function show(section) {
  for (const id of ["signin", "list", "detail"]) $(id).hidden = id !== section;
}

function when(iso) {
  if (!iso) return "";
  const d = new Date(iso);
  return isNaN(d) ? iso : d.toLocaleString();
}

// ---------- sign-in ----------

function b64url(bytes) {
  let s = "";
  for (const b of new Uint8Array(bytes)) s += String.fromCharCode(b);
  return btoa(s).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

function randomString() {
  return b64url(crypto.getRandomValues(new Uint8Array(32)));
}

function redirectUri() {
  return location.origin + "/ui/";
}

async function startOidc() {
  const o = config.oidc;
  const verifier = randomString();
  const state = randomString();
  const challenge = b64url(await crypto.subtle.digest("SHA-256", new TextEncoder().encode(verifier)));
  sessionStorage.setItem(PKCE, JSON.stringify({ verifier, state }));
  const url = new URL(o.authorization_endpoint);
  url.search = new URLSearchParams({
    response_type: "code",
    client_id: o.client_id,
    redirect_uri: redirectUri(),
    scope: o.scope || "openid",
    code_challenge: challenge,
    code_challenge_method: "S256",
    state,
  }).toString();
  location.assign(url.toString());
}

// Finishes a sign-in when the provider sends the browser back with a code.
async function finishOidc() {
  const params = new URLSearchParams(location.search);
  if (!params.has("code") && !params.has("error")) return;
  history.replaceState(null, "", "/ui/" + location.hash);
  const saved = JSON.parse(sessionStorage.getItem(PKCE) || "null");
  sessionStorage.removeItem(PKCE);
  if (params.has("error")) throw new Error("Sign-in did not finish: " + params.get("error"));
  if (!config.oidc || !saved || saved.state !== params.get("state")) {
    throw new Error("Sign-in did not match the one this page started. Please sign in again.");
  }
  const response = await fetch(config.oidc.token_endpoint, {
    method: "POST",
    headers: { "Content-Type": "application/x-www-form-urlencoded" },
    body: new URLSearchParams({
      grant_type: "authorization_code",
      code: params.get("code"),
      redirect_uri: redirectUri(),
      client_id: config.oidc.client_id,
      code_verifier: saved.verifier,
    }),
  });
  if (!response.ok) throw new Error("The sign-in service refused the sign-in.");
  const body = await response.json();
  if (!body.access_token) throw new Error("The sign-in service sent no access token.");
  sessionStorage.setItem(TOKEN, body.access_token);
}

function signOut() {
  sessionStorage.removeItem(TOKEN);
  $("who").textContent = "";
  $("signout").hidden = true;
  const end = config.oidc && config.oidc.end_session_endpoint;
  if (end) {
    const url = new URL(end);
    url.search = new URLSearchParams({
      client_id: config.oidc.client_id,
      post_logout_redirect_uri: redirectUri(),
    }).toString();
    location.assign(url.toString());
    return;
  }
  route();
}

// ---------- API ----------

async function api(path) {
  const token = sessionStorage.getItem(TOKEN);
  const response = await fetch(path, {
    headers: token ? { Authorization: "Bearer " + token } : {},
    cache: "no-store",
  });
  if (response.status === 401) {
    sessionStorage.removeItem(TOKEN);
    throw Object.assign(new Error("Please sign in again."), { signin: true });
  }
  let body = null;
  try { body = await response.json(); } catch { /* not JSON */ }
  if (!response.ok) {
    const detail = body && (body.detail || body.error);
    throw new Error(typeof detail === "string" ? detail : "The server answered " + response.status + ".");
  }
  return body;
}

// ---------- views ----------

async function showList() {
  show("list");
  const state = $("state").value;
  const q = new URLSearchParams({ limit: "100" });
  if (state) q.set("state", state);
  const body = await api("/v1/incidents?" + q);
  const rows = $("rows");
  rows.replaceChildren();
  for (const i of body.incidents || []) {
    const tr = el("tr", { tabindex: "0" },
      el("td", {}, when(i.created_at)),
      el("td", {}, el("code", {}, i.pipeline_id)),
      el("td", {}, el("span", { class: "state " + i.state }, i.state.replace(/_/g, " "))),
      el("td", {}, i.summary || i.cause || ""));
    const open = () => { location.hash = "#/incidents/" + encodeURIComponent(i.id); };
    tr.addEventListener("click", open);
    tr.addEventListener("keydown", (e) => { if (e.key === "Enter") open(); });
    rows.append(tr);
  }
  $("empty").hidden = rows.children.length > 0;
}

function facts(pairs) {
  const dl = el("dl");
  for (const [k, v] of pairs) {
    if (v === null || v === undefined || v === "" || (Array.isArray(v) && !v.length)) continue;
    dl.append(el("dt", {}, k), el("dd", {}, v instanceof Node ? v : String(v)));
  }
  return dl;
}

function step(title, ...body) {
  return el("li", {}, el("h3", {}, title), ...body);
}

async function showIncident(id) {
  show("detail");
  const i = await api("/v1/incidents/" + encodeURIComponent(id));
  const chain = el("ol", { class: "chain" });

  chain.append(step("What started it",
    facts([
      ["Pipeline", el("code", {}, i.pipeline_id)],
      ["Run", i.run_id ? el("code", {}, i.run_id) : ""],
      ["Trigger", i.trigger],
      ["Severity", i.severity],
      ["Opened", when(i.created_at)],
    ])));

  if (i.cause || i.summary) {
    chain.append(step("What the agents found", facts([["Cause", i.cause], ["Summary", i.summary]])));
  }

  for (const e of i.evidence || []) {
    const tools = (e.tool_calls || []).map((t) => el("pre", {}, t));
    chain.append(step(`${e.seq}. ${e.agent}: ${e.claim}`,
      facts([
        ["Evidence", (e.evidence_ids || []).join(", ")],
        ["Model", e.model ? `${e.model} (prompt ${e.prompt_version || "?"})` : ""],
        ["Confidence", typeof e.confidence === "number" ? e.confidence.toFixed(2) : e.confidence],
        ["At", when(e.created_at)],
      ]),
      ...tools));
  }

  if (i.fix) {
    const f = i.fix;
    chain.append(step("Proposed fix: " + (f.summary || f.kind),
      facts([["Kind", f.kind], ["Changes version", f.base_version]]),
      el("pre", {}, JSON.stringify(f.change, null, 2))));
    chain.append(step("Trial run",
      facts([
        ["Run", f.trial_run_id ? el("code", {}, f.trial_run_id) : "not started"],
        ["Result", f.trial_state],
        ["Reason", f.trial_reason],
      ])));
  }

  chain.append(step("Decision",
    facts([
      ["State", el("span", { class: "state " + i.state }, i.state.replace(/_/g, " "))],
      ["Handed over because", i.handover_reason],
      ["Decided by", i.decided_by],
      ["Applied as version", i.applied_version],
      ["Rerun", i.repair_run_id ? el("code", {}, i.repair_run_id) : ""],
      ["Model calls", i.model_calls],
      ["Trial runs", i.trial_runs],
      ["Updated", when(i.updated_at)],
    ])));

  $("chain").replaceChildren(el("h2", {}, i.summary || "Incident"), el("p", { class: "muted" }, el("code", {}, i.id)), chain);
}

async function whoami() {
  const me = await api("/v1/whoami");
  $("who").textContent = `${me.subject} · tenant ${me.tenant}`;
  $("signout").hidden = false;
}

async function route() {
  showError("");
  try {
    if (!sessionStorage.getItem(TOKEN)) {
      $("oidc-box").hidden = !config.oidc;
      show("signin");
      return;
    }
    if (!$("who").textContent) await whoami();
    const m = location.hash.match(/^#\/incidents\/(.+)$/);
    if (m) await showIncident(decodeURIComponent(m[1]));
    else await showList();
  } catch (e) {
    if (e.signin) { $("who").textContent = ""; $("signout").hidden = true; show("signin"); }
    showError(e.message);
  }
}

async function main() {
  try {
    const r = await fetch("/ui/config.json", { cache: "no-store" });
    if (r.ok) config = await r.json();
  } catch { /* keep API-key sign-in */ }
  let pending = "";
  try {
    await finishOidc();
  } catch (e) {
    pending = e.message;
  }
  $("oidc-signin").addEventListener("click", () => startOidc().catch((e) => showError(e.message)));
  $("key-form").addEventListener("submit", (e) => {
    e.preventDefault();
    const key = $("key").value.trim();
    if (!key) return;
    sessionStorage.setItem(TOKEN, key);
    $("key").value = "";
    route();
  });
  $("signout").addEventListener("click", signOut);
  $("refresh").addEventListener("click", route);
  $("state").addEventListener("change", route);
  window.addEventListener("hashchange", route);
  await route();
  if (pending) showError(pending);
}

main();
