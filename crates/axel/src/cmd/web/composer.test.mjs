// Run with node --test crates/axel/src/cmd/web/composer.test.mjs.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { createContext, runInContext } from "node:vm";

test("the composer preserves its attachment and text pins through refreshes and failed sends", async () => {
  const elements = new Map();
  function element(id) {
    if (!elements.has(id)) {
      elements.set(id, {
        value: "",
        classList: { toggle() {} },
        handlers: {},
        addEventListener(event, handler) { this.handlers[event] = handler; },
        focus() {},
      });
    }
    return elements.get(id);
  }

  const atlas = { agent: "Atlas", session_id: "A" };
  const nova = { agent: "Nova", session_id: "B" };
  let implicitTarget = atlas;
  const snapshot = () => ({
    implicit_target: implicitTarget,
    agents: [],
    known_agents: [],
    live: [atlas, nova].map(({ agent, session_id }) => ({ agent, id: session_id, managed: true, mode: "plan" })),
  });
  const reply = (data, ok = true) => ({ ok, json: async () => data });
  const sends = [];
  let rejectSend = true;
  let finishUpload;
  const context = createContext({
    AbortController, setTimeout, clearTimeout,
    document: {
      body: { dataset: { view: "composer" } },
      getElementById: element,
      addEventListener() {},
    },
    EventSource: class {},
    async fetch(url, options) {
      if (url === "/api/thread") return reply(snapshot());
      if (url === "/api/attach") {
        return new Promise((resolve) => {
          finishUpload = () => resolve(reply({ attachments: [{ path: "/report", name: "report" }] }));
        });
      }
      assert.equal(url, "/api/send");
      sends.push(JSON.parse(options.body));
      return rejectSend ? reply({ error: "offline" }, false) : reply({});
    },
  });
  const inPage = (code) => runInContext(code, context);
  inPage(readFileSync(new URL("./assets/app.js", import.meta.url), "utf8"));
  await inPage("load()");

  const upload = inPage('receiveAttachments([], "/report")');
  implicitTarget = nova;
  await inPage("load()");
  assert.match(element("target").innerHTML, /Atlas/);
  finishUpload();
  await upload;
  await inPage("send(false)");
  assert.deepEqual(sends[0], { text: "", steer: false, attachments: ["/report"], target: atlas });
  assert.match(element("target").innerHTML, /Atlas/);
  assert.match(element("attachments").innerHTML, /report/);

  rejectSend = false;
  await inPage("send(false)");
  assert.deepEqual(sends[1], sends[0]);
  assert.match(element("target").innerHTML, /Nova/);

  const secondUpload = inPage('receiveAttachments([], "/report")');
  implicitTarget = atlas;
  await inPage("load()");
  finishUpload();
  await secondUpload;
  element("attachments").handlers.click({ target: { closest: () => ({ dataset: { remove: "0" } }) } });
  assert.match(element("target").innerHTML, /Atlas/);
  element("input").value = "new draft";
  element("input").handlers.input({});
  await inPage("send(false)");
  assert.deepEqual(sends[2], { text: "new draft", steer: false, attachments: [], target: atlas });

  rejectSend = true;
  element("input").value = "@Vega review this";
  element("input").handlers.input({});
  assert.match(element("target").innerHTML, /Vega.*summon/);
  implicitTarget = nova;
  await inPage("load()");
  await inPage("send(false)");
  assert.deepEqual(sends[3], { text: "@Vega review this", steer: false, attachments: [], target: atlas });
  assert.equal(element("input").value, "@Vega review this");
  assert.match(element("target").innerHTML, /Vega.*summon/);
  element("input").value = "review this";
  element("input").handlers.input({});
  assert.match(element("target").innerHTML, /Atlas/);
});

test("cache reads stand beside the tokens, dimmed, and the tooltip says what each counts", () => {
  const element = () => ({ value: "", classList: { toggle() {} }, addEventListener() {}, focus() {} });
  const context = createContext({
    AbortController, setTimeout, clearTimeout,
    document: { body: { dataset: { view: "composer" } }, getElementById: element, addEventListener() {} },
    EventSource: class {},
    fetch: () => new Promise(() => {}),
  });
  const inPage = (code) => runInContext(code, context);
  inPage(readFileSync(new URL("./assets/app.js", import.meta.url), "utf8"));
  const strip = inPage('usageStrip("atlas", null, 180005, 4000000, 1.5, null, "idle")');
  assert.match(strip, /<b>180k<\/b> <span class="dim">~\$1\.50<\/span> <span class="dim cached">4M cached<\/span>/);
  assert.match(strip, /title="180,005 tokens: input, cache writes and output · 4,000,000 read from the cache, not counted"/);
  // Only read from the cache: the reads still show.
  assert.match(inPage('usageStrip("fable", null, 0, 900000, 0, null, "idle")'), /<b>0<\/b>.*900k cached/);
  // No cache reads, no note.
  const plain = inPage('usageStrip("vega", null, 1200, 0, 0, null, "idle")');
  assert.doesNotMatch(plain, /cached/);
  assert.match(plain, /title="1,200 tokens: input, cache writes and output"/);
});

test("the file picker looks files up, binds a pick to its session and keeps the word until it attached", async () => {
  const elements = new Map();
  function element(id) {
    if (!elements.has(id)) {
      elements.set(id, {
        value: "", selectionStart: 0, selectionEnd: 0, readOnly: false, hidden: true, innerHTML: "", textContent: "",
        classList: { toggle() {}, add() {}, remove() {} },
        handlers: {},
        addEventListener(event, handler) { this.handlers[event] = handler; },
        // The mention list's highlighted row, for Enter to complete.
        querySelector(selector) {
          const name = /class="on[^"]*" data-name="([^"]*)"/.exec(this.innerHTML);
          return selector === ".on" && name ? { dataset: { name: name[1] } } : null;
        },
        focus() {},
      });
    }
    return elements.get(id);
  }
  const atlas = { agent: "Atlas", session_id: "A" };
  const reply = (data, ok = true) => ({ ok, json: async () => data });
  const pending = [];
  const posted = [];
  const context = createContext({
    AbortController, setTimeout, clearTimeout,
    document: { body: { dataset: { view: "composer" } }, getElementById: element, addEventListener() {} },
    EventSource: class {},
    async fetch(url, options) {
      if (url === "/api/thread") {
        return reply({ implicit_target: atlas, agents: [], known_agents: [{ name: "Nova" }], live: [{ agent: "Atlas", id: "A", managed: true, mode: "plan" }] });
      }
      if (url === "/api/draft") return reply({ generation: 1 });
      const body = JSON.parse(options.body);
      posted.push({ url, body });
      return new Promise((resolve) => pending.push({ url, body, answer: (data, ok = true) => resolve(reply(data, ok)) }));
    },
  });
  const inPage = (code) => runInContext(code, context);
  inPage(readFileSync(new URL("./assets/app.js", import.meta.url), "utf8"));
  await inPage("load()");
  const input = element("input");
  const files = element("files");
  const settle = () => new Promise((resolve) => setTimeout(resolve, 0));
  const type = (value) => { input.value = value; input.selectionStart = input.selectionEnd = value.length; input.handlers.input({}); };
  const key = (k, extra = {}) => {
    const e = { key: k, shiftKey: false, ctrlKey: false, metaKey: false, altKey: false, prevented: false, preventDefault() { this.prevented = true; }, ...extra };
    input.handlers.keydown(e);
    return e;
  };
  const answer = async (data, ok = true) => { pending.shift().answer(data, ok); await settle(); await settle(); };

  // Ctrl+G looks the word at the caret up for the draft's recipient.
  type("look at mai");
  assert.equal(key("g", { ctrlKey: true }).prevented, true);
  assert.equal(files.hidden, false);
  assert.match(files.innerHTML, /searching files/);
  assert.deepEqual(posted.at(-1), { url: "/api/files", body: { word: "mai", text: "look at mai", target: atlas } });
  // Typing asks again; the older reply, arriving last, is dropped.
  type("look at main");
  const [first, second] = pending.splice(0, 2);
  second.answer({ state: "ok", session_id: "A", files: ["src/main.rs", "main.c"], more: false });
  await settle(); await settle();
  first.answer({ state: "ok", session_id: "A", files: ["stale.rs"], more: false });
  await settle(); await settle();
  assert.match(files.innerHTML, /src\/main\.rs.*main\.c/);
  assert.doesNotMatch(files.innerHTML, /stale/);

  // ↓ then Enter picks main.c: the word stays, and the draft is locked, until it attached.
  key("ArrowDown");
  assert.equal(key("Enter").prevented, true);
  assert.deepEqual(posted.at(-1), { url: "/api/attach", body: { file: "main.c", session_id: "A", text: "look at main", target: atlas } });
  assert.equal(input.value, "look at main");
  assert.equal(input.readOnly, true);
  await answer({ error: "the draft goes to another agent now; look the file up again" }, false);
  assert.equal(input.value, "look at main", "a failed pick keeps the word");
  assert.equal(input.readOnly, false);
  assert.match(element("status").textContent, /another agent/);
  assert.doesNotMatch(element("attachments").innerHTML, /main\.c/);

  key("g", { ctrlKey: true });
  await answer({ state: "ok", session_id: "A", files: ["main.c"], more: false });
  key("Tab");
  await answer({ attachments: [{ path: "/w/main.c", name: "main.c" }], note: "main.c is over 5 MiB: it goes as a link, not inline" });
  assert.equal(input.value, "look at ");
  assert.match(element("attachments").innerHTML, /main\.c/);
  assert.match(element("status").textContent, /as a link/);
  assert.equal(files.hidden, true);

  // Tab on a path-shaped word attaches the only match at once.
  type("see ./src/ma and");
  input.selectionStart = input.selectionEnd = "see ./src/ma".length;
  assert.equal(key("Tab").prevented, true);
  assert.equal(posted.at(-1).body.word, "./src/ma");
  await answer({ state: "ok", session_id: "A", files: ["src/main.rs"], more: false });
  assert.deepEqual(posted.at(-1).body, { file: "src/main.rs", session_id: "A", text: "see ./src/ma and", target: atlas });
  await answer({ attachments: [{ path: "/w/src/main.rs", name: "main.rs" }] });
  assert.equal(input.value, "see and", "the word and the space it doubled are gone");

  // A draft edited while a Tab lookup is in flight is not picked for.
  const attaches = () => posted.filter((p) => p.url === "/api/attach").length;
  const attached = attaches();
  type("./src/ma");
  key("Tab");
  type("./src/mai");
  for (const p of pending.splice(0)) p.answer({ state: "ok", session_id: "A", files: ["src/main.rs"], more: false });
  await settle(); await settle();
  assert.equal(attaches(), attached, "no pick from a lookup the draft moved past");
  assert.match(files.innerHTML, /src\/main\.rs/, "the list shows the newer lookup instead");

  // A reply for another session resets the selection; the pick goes to it.
  key("Escape");
  type("x");
  key("g", { ctrlKey: true });
  await answer({ state: "ok", session_id: "A", files: ["a.rs", "b.rs"], more: false });
  key("ArrowDown");
  type("xy");
  await answer({ state: "ok", session_id: "B", files: ["a.rs", "c.rs"], more: false });
  key("Enter");
  assert.deepEqual(posted.at(-1).body, { file: "a.rs", session_id: "B", text: "xy", target: atlas });
  await answer({ attachments: [{ path: "/w/a.rs", name: "a.rs" }] });

  // No local recipient: the list closes and says why. Esc never stops the agent.
  type("y");
  key("g", { ctrlKey: true });
  await answer({ state: "needs_restart", session_id: "A", error: "this agent's host predates file search; restart its session" });
  assert.equal(files.hidden, true);
  assert.match(element("status").textContent, /restart its session/);
  key("g", { ctrlKey: true });
  key("Escape");
  assert.equal(files.hidden, true);
  assert.ok(!posted.some((p) => p.url === "/api/cancel"));
  await answer({ state: "ok", session_id: "A", files: ["late.rs"], more: false });
  assert.equal(files.hidden, true, "a reply after Esc stays hidden");
  // Rows from before an edit can't be picked until the lookup for the edit answers.
  type("main");
  key("g", { ctrlKey: true });
  await answer({ state: "ok", session_id: "A", files: ["main.rs"], more: false });
  type("mainx");
  const before = posted.filter((p) => p.url === "/api/attach").length;
  assert.equal(key("Enter").prevented, true, "Enter neither sends nor picks");
  assert.equal(key("Tab").prevented, true);
  assert.equal(posted.filter((p) => p.url === "/api/attach").length, before);
  assert.ok(!posted.some((p) => p.url === "/api/send"));
  assert.equal(input.value, "mainx");
  await answer({ state: "ok", session_id: "A", files: [], more: false });
  assert.match(files.innerHTML, /no matching files/);
  key("Escape");

  // A caret moved within the word while a Tab lookup is out: the old single match is not
  // picked, and the new prefix is looked up instead.
  type("./src/ma");
  key("Tab");
  input.selectionStart = input.selectionEnd = "./src/m".length;
  input.handlers.keyup({ key: "ArrowLeft" });
  assert.equal(posted.at(-1).body.word, "./src/m", "the prefix at the caret is looked up again");
  await answer({ state: "ok", session_id: "A", files: ["src/main.rs"], more: false });
  await answer({ state: "ok", session_id: "A", files: ["src/main.rs", "src/mod.rs"], more: false });
  assert.equal(posted.filter((p) => p.url === "/api/attach").length, before, "no pick for the prefix the caret left");
  assert.equal(input.value, "./src/ma");
  assert.match(files.innerHTML, /src\/mod\.rs/);
  // The rows are for this caret; moving it again makes them wait.
  input.selectionStart = input.selectionEnd = "./src/".length;
  assert.equal(key("Enter").prevented, true);
  assert.equal(posted.filter((p) => p.url === "/api/attach").length, before);
  pending.splice(0);
  key("Escape");

  // Enter while the first lookup is out neither sends nor picks.
  type("draft q");
  key("g", { ctrlKey: true });
  assert.match(files.innerHTML, /searching files/);
  assert.equal(key("Enter").prevented, true);
  assert.ok(!posted.some((p) => p.url === "/api/send"), "the unfinished draft is not sent");
  await answer({ state: "ok", session_id: "A", files: ["q.rs"], more: false });
  assert.equal(input.value, "draft q");
  key("Escape");

  // A word that turns into a mention closes the list; the mention list keeps its keys.
  type("");
  key("g", { ctrlKey: true });
  await answer({ state: "ok", session_id: "A", files: ["notes.md"], more: false });
  assert.equal(files.hidden, false);
  type("@N");
  assert.equal(files.hidden, true, "an @word is not looked up");
  assert.equal(element("suggest").hidden, false);
  key("Enter");
  assert.equal(input.value, "@Nova ");
  assert.equal(posted.filter((p) => p.url === "/api/attach").length, before);

  // `@names` and slash commands are not looked up.
  for (const word of ["@Nov", "/compact"]) {
    type(word);
    const before = posted.length;
    key("g", { ctrlKey: true });
    assert.equal(posted.length, before, word);
  }
});
