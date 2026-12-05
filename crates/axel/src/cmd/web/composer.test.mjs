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
