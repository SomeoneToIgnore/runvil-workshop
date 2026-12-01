// The agent panel (src/parts/agent/agent-panel.ts) in jsdom over a fake
// WebSocket: a new panel launches once per agent list; Continue Last
// resumes the newest listed conversation, or launches when none is
// listed, and keeps the session in its params once acknowledged; Resume
// Conversation shows the agent menu in place of the session until a
// resume is acknowledged, and reveals the tab that already holds a picked
// conversation; a restored tab resumes its listed conversation or
// launches; closing a tab ends its conversation. Run: node test/agent-panel.mjs
import { writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { isDeepStrictEqual } from "node:util";
import * as esbuild from "esbuild";
import { JSDOM } from "jsdom";
import { assertNoLeaks } from "./helpers/leak-check.mjs";

const testDir = path.dirname(fileURLToPath(import.meta.url));

const bundle = await esbuild.build({
  stdin: {
    contents: `
      export * as lifecycle from "@workshop/platform/lifecycle";
      export { registerService } from "@workshop/platform/service-registry";
      export { TOAST_STACK } from "./src/services/toast-service.ts";
      export { AgentPanel } from "./src/parts/agent/agent-panel.ts";
    `,
    resolveDir: path.join(testDir, ".."),
    loader: "ts",
  },
  bundle: true,
  write: false,
  format: "esm",
  platform: "browser",
  target: "es2022",
  logLevel: "silent",
  loader: { ".css": "empty" },
});

const dom = new JSDOM("<!doctype html><html><body></body></html>", {
  url: "http://127.0.0.1:7910/",
  pretendToBeVisual: true,
});
const { window } = dom;
for (const key of ["document", "HTMLElement", "Node", "Element", "Event", "KeyboardEvent"]) {
  if (!(key in globalThis) && key in window) {
    globalThis[key] = window[key];
  }
}
globalThis.window = window;
globalThis.document = window.document;
globalThis.location = window.location;
globalThis.Event = window.Event;
globalThis.KeyboardEvent = window.KeyboardEvent;
globalThis.CustomEvent = window.CustomEvent;
globalThis.getComputedStyle = window.getComputedStyle.bind(window);
globalThis.requestAnimationFrame = window.requestAnimationFrame.bind(window);
globalThis.cancelAnimationFrame = window.cancelAnimationFrame.bind(window);
globalThis.fetch = (url) => Promise.reject(new Error(`unexpected fetch in the agent-panel test: ${url}`));
Object.defineProperty(globalThis, "navigator", {
  configurable: true,
  value: { platform: "Win32", userAgent: "jsdom" },
});

const fakeSockets = [];
class FakeWebSocket {
  static OPEN = 1;
  readyState = 0;
  sent = [];
  onopen = null;
  onclose = null;
  onerror = null;
  onmessage = null;
  constructor(url) {
    this.url = url;
    fakeSockets.push(this);
  }
  send(data) {
    this.sent.push(JSON.parse(data));
  }
  close() {
    this.readyState = 3;
  }
  open() {
    this.readyState = 1;
    this.onopen?.();
  }
  message(frame) {
    this.onmessage?.({ data: JSON.stringify(frame) });
  }
}
globalThis.WebSocket = FakeWebSocket;

const bundlePath = path.join(os.tmpdir(), "runvil-agent-panel-test.mjs");
await writeFile(bundlePath, bundle.outputFiles[0].text);
const { lifecycle, registerService, TOAST_STACK, AgentPanel } = await import(pathToFileURL(bundlePath).href);

registerService(TOAST_STACK, () => ({
  element: document.createElement("div"),
  show: () => undefined,
}));

const failures = [];
function check(name, condition) {
  if (!condition) failures.push(name);
}

const CONVERSATION = { session: "c3d4", agent: "research", title: "What do the notes say?" };
const agentsFrame = (resumable) => ({ type: "agents", agents: ["chat", "research"], resumable });
const acknowledgment = { type: "agent_session", session: "c3d4", agent: "research" };

function openPanel(params, revealed = () => false) {
  const updates = [];
  const closes = [];
  const panel = new AgentPanel(undefined, undefined, undefined, revealed);
  panel.init({
    params,
    api: {
      title: "New Agent",
      updateParameters: (update) => updates.push(update),
      close: () => closes.push(true),
    },
  });
  const wire = fakeSockets.at(-1);
  wire.open();
  return { panel, wire, updates, closes };
}

await assertNoLeaks(lifecycle, () => {
  {
    const { panel, wire } = openPanel({ instance: "a" });
    wire.message(agentsFrame([CONVERSATION]));
    check(
      "a new panel launches the default agent once for one agent list",
      isDeepStrictEqual(wire.sent, [{ type: "launch", agent: "chat" }]),
    );
    panel.dispose();
  }

  {
    const { panel, wire, updates } = openPanel({ instance: "b", resume: "last" });
    wire.message(agentsFrame([CONVERSATION]));
    check(
      "continue last resumes the newest listed conversation",
      isDeepStrictEqual(wire.sent, [{ type: "resume", session: "c3d4" }]),
    );
    wire.message(acknowledgment);
    check(
      "an answered resume keeps the session in the panel's params in place of the resume",
      isDeepStrictEqual(updates, [{ instance: "b", session: "c3d4", resume: undefined }]),
    );
    panel.dispose();
  }

  {
    const { panel, wire } = openPanel({ instance: "c", resume: "last" });
    wire.message(agentsFrame([]));
    check(
      "continue last with nothing listed launches the default agent",
      isDeepStrictEqual(wire.sent, [{ type: "launch", agent: "chat" }]),
    );
    panel.dispose();
  }

  {
    const { panel, wire } = openPanel({ instance: "d", resume: "pick" });
    wire.message(agentsFrame([CONVERSATION]));
    const menu = panel.element.querySelector(".ws-agent-menu");
    check("resume conversation shows the menu and sends nothing", menu !== null && wire.sent.length === 0);
    const pick = [...(menu?.querySelectorAll("button") ?? [])].find(
      (button) => button.textContent === "What do the notes say? (research)",
    );
    pick?.click();
    check(
      "picking a listed conversation resumes it",
      isDeepStrictEqual(wire.sent, [{ type: "resume", session: "c3d4" }]),
    );
    wire.message(acknowledgment);
    check(
      "the answered resume replaces the menu with the session",
      panel.element.querySelector(".ws-agent-menu") === null,
    );
    panel.dispose();
  }

  {
    const { panel, wire } = openPanel({ instance: "e", session: "c3d4" });
    wire.message(agentsFrame([CONVERSATION]));
    check(
      "a restored tab resumes the conversation its params name when the server lists it",
      isDeepStrictEqual(wire.sent, [{ type: "resume", session: "c3d4" }]),
    );
    wire.message(acknowledgment);
    panel.dispose();
    check(
      "closing a tab with a session ends its conversation on the server before the socket closes",
      isDeepStrictEqual(wire.sent.at(-1), { type: "close" }),
    );
  }

  {
    const { panel, wire } = openPanel({ instance: "f", session: "gone" });
    wire.message(agentsFrame([CONVERSATION]));
    check(
      "a restored tab whose conversation is not listed launches a new chat",
      isDeepStrictEqual(wire.sent, [{ type: "launch", agent: "chat" }]),
    );
    panel.dispose();
    check(
      "closing a tab before its session is acknowledged sends no close",
      isDeepStrictEqual(wire.sent, [{ type: "launch", agent: "chat" }]),
    );
  }

  {
    const revealed = [];
    const { panel, wire, closes } = openPanel({ instance: "g", resume: "pick" }, (session) => {
      revealed.push(session);
      return true;
    });
    wire.message(agentsFrame([CONVERSATION]));
    [...panel.element.querySelectorAll(".ws-agent-menu button")]
      .find((button) => button.textContent === "What do the notes say? (research)")
      ?.click();
    check(
      "picking a conversation another tab holds reveals that tab and closes this one",
      isDeepStrictEqual([revealed, closes, wire.sent], [["c3d4"], [true], []]),
    );
    panel.dispose();
  }
});

if (failures.length > 0) {
  console.error(`agent-panel: ${failures.length} failure(s)`);
  for (const failure of failures) console.error(`  - ${failure}`);
  process.exit(1);
}
console.log("agent-panel: all assertions passed");
process.exit(0);
