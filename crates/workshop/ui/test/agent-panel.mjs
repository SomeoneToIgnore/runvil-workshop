// The agent panel (src/parts/agent/agent-panel.ts) in jsdom over a fake
// WebSocket: a new panel launches once per socket connection; a restored
// tab resumes its listed conversation or launches; closing a tab releases
// its conversation; deleting the tab's own chat closes the tab or starts a
// new chat in it; deleting a chat, its refusals, and fresh lists keep the
// tab's chats in step. Run: node test/agent-panel.mjs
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
const { lifecycle, registerService, TOAST_STACK, AgentPanel } = await import(
  pathToFileURL(bundlePath).href
);

const toasts = [];
registerService(TOAST_STACK, () => ({
  element: document.createElement("div"),
  show: (message, kind) => toasts.push([message, kind]),
}));

const failures = [];
function check(name, condition) {
  if (!condition) failures.push(name);
}

const CONVERSATION = { session: "c3d4", agent: "research", title: "What do the notes say?" };
const agentsFrame = (resumable) => ({ type: "agents", agents: ["chat", "research"], resumable });
const acknowledgment = { type: "agent_session", session: "c3d4", agent: "research" };


const OTHER = { session: "e5f6", agent: "chat", title: "Hello" };
const otherButton = (panel, label) =>
  [...panel.element.querySelectorAll(".ws-agent-menu button")].find(
    (button) => button.getAttribute("aria-label") === label || button.textContent === label,
  );
const menuOf = (panel) => panel.element.querySelector(".ws-agent-menu");

function openPanel(params, revealed = () => false, windowChats = {}, isVisible = true) {
  const updates = [];
  const closes = [];
  const shown = [];
  const chats = {
    show: (session) => shown.push(session),
    remove: windowChats.remove ?? (() => false),
    closeIfOthers: windowChats.closeIfOthers ?? (() => false),
  };
  const panel = new AgentPanel(undefined, undefined, undefined, revealed, chats);
  panel.init({
    params,
    api: {
      title: "New Agent",
      isVisible,
      updateParameters: (update) => updates.push(update),
      close: () => closes.push(true),
    },
  });
  const wire = fakeSockets.at(-1);
  wire.open();
  return { panel, wire, updates, closes, shown };
}

function refusedPanel(instance) {
  const opened = openPanel({ instance, session: "c3d4" });
  opened.wire.message(agentsFrame([CONVERSATION]));
  opened.wire.message({ type: "error", message: "the agent could not resume" });
  return opened;
}

function resumedPanel(instance, listed, windowChats) {
  const opened = openPanel({ instance, session: "c3d4" }, () => false, windowChats);
  opened.wire.message(agentsFrame(listed));
  opened.wire.message(acknowledgment);
  return opened;
}

await assertNoLeaks(lifecycle, async () => {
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
    const { panel, wire, updates } = openPanel({ instance: "e", session: "c3d4" });
    wire.message(agentsFrame([CONVERSATION]));
    check(
      "a restored tab resumes the conversation its params name when the server lists it",
      isDeepStrictEqual(wire.sent, [{ type: "resume", session: "c3d4" }]),
    );
    wire.message(acknowledgment);
    check(
      "an answered resume keeps the session in the panel's params",
      isDeepStrictEqual(updates, [{ instance: "e", session: "c3d4" }]),
    );
    panel.dispose();
    check(
      "a panel torn down without a tab close, as a reload does, sends no close",
      isDeepStrictEqual(wire.sent, [{ type: "resume", session: "c3d4" }]),
    );
  }

  {
    const { panel, wire } = openPanel({ instance: "h" });
    wire.message(agentsFrame([]));
    wire.message({ type: "agent_session", session: "a1b2", agent: "chat" });
    panel.closeConversation();
    check(
      "closing the tab releases its conversation on the server",
      isDeepStrictEqual(wire.sent.at(-1), { type: "close" }),
    );
    panel.dispose();
  }

  {
    const { panel, wire } = resumedPanel("d", [CONVERSATION]);
    const listed = panel.listChats();
    check(
      "listing the chats asks the server for a fresh list",
      isDeepStrictEqual(wire.sent.at(-1), { type: "list" }),
    );
    wire.message(agentsFrame([CONVERSATION, OTHER]));
    check(
      "the list answers with the conversations the server lists now",
      isDeepStrictEqual(await listed, [CONVERSATION, OTHER]),
    );
    panel.dispose();
  }

  {
    const { panel, wire } = openPanel({ instance: "d2" });
    wire.readyState = 0;
    const listed = panel.listChats();
    wire.open();
    wire.message(agentsFrame([CONVERSATION]));
    check(
      "listing the chats before the socket opens answers with the list the connection brings",
      isDeepStrictEqual(await listed, [CONVERSATION]),
    );
    panel.dispose();
  }

  {
    const { panel, wire } = openPanel({ instance: "u" });
    wire.message(agentsFrame([]));
    wire.message(agentsFrame([OTHER]));
    const pushed = wire.sent.length;
    wire.open();
    wire.message(agentsFrame([OTHER]));
    check(
      "a list pushed while a launch waits sends nothing more, and a new connection sends the launch again",
      pushed === 1 &&
      isDeepStrictEqual(wire.sent, [
        { type: "launch", agent: "chat" },
        { type: "launch", agent: "chat" },
      ]),
    );
    panel.dispose();
  }

  {
    const { panel, wire } = resumedPanel("q", [CONVERSATION]);
    panel.deleteConversation();
    check(
      "deleting the tab's own chat asks the server over this tab's socket",
      isDeepStrictEqual(wire.sent.at(-1), { type: "discard", session: "c3d4" }),
    );
    wire.message({ type: "discarded", session: "c3d4" });
    wire.message(agentsFrame([]));
    check(
      "once discarded, the last chat tab starts a new chat in place",
      isDeepStrictEqual(wire.sent.at(-1), { type: "launch", agent: "chat" }),
    );
    wire.message({ type: "agent_session", session: "a1b2", agent: "chat" });
    panel.closeConversation();
    check(
      "closing the tab then releases the new chat",
      isDeepStrictEqual(wire.sent.at(-1), { type: "close" }),
    );
    panel.dispose();
  }

  {
    const closing = [];
    const { panel, wire } = resumedPanel("r", [CONVERSATION], {
      closeIfOthers: (except) => closing.push(except) > 0,
    });
    panel.deleteConversation();
    wire.message({ type: "discarded", session: "c3d4" });
    wire.message(agentsFrame([]));
    panel.closeConversation();
    check(
      "beside other chat tabs, the tab whose chat was deleted closes and sends nothing more",
      closing.length === 1 &&
      closing[0] === panel &&
      isDeepStrictEqual(wire.sent, [
        { type: "resume", session: "c3d4" },
        { type: "discard", session: "c3d4" },
      ]),
    );
    panel.dispose();
  }

  {
    const refusal = "the conversation is open in a chat tab; close that tab to delete it";
    const { panel, wire } = resumedPanel("t", [CONVERSATION]);
    toasts.length = 0;
    panel.deleteConversation();
    wire.message({ type: "discard_refused", session: "c3d4", message: refusal, released: false });
    wire.message(agentsFrame([]));
    check(
      "a refused delete shows the server's message as a toast, keeps the transcript, and a later list starts nothing",
      isDeepStrictEqual(toasts, [[refusal, "error"]]) &&
      panel.service.items.every((item) => item.kind !== "error") &&
      isDeepStrictEqual(wire.sent.at(-1), { type: "discard", session: "c3d4" }),
    );
    panel.dispose();
  }

  {
    const diverged = "the run could not be recorded: replay diverged at record 7 of run 1";
    const { panel, wire } = resumedPanel("t3", [CONVERSATION]);
    toasts.length = 0;
    wire.message({ type: "session_ended", session: "c3d4", message: diverged });
    wire.onclose?.();
    panel.service.wire.connect();
    const rewire = fakeSockets.at(-1);
    rewire.open();
    check(
      "a session the server ends after its resume was acknowledged releases the tab: the message in its transcript, no toast, the composer off, no chat claimed, the launchers shown, and no resume on the next connection",
      panel.service.items.some((item) => item.kind === "error") &&
      toasts.length === 0 &&
      panel.service.started === false &&
      panel.sessionId() === null &&
      panel.element.querySelector(".ws-agent-menu__error")?.textContent === diverged &&
      !rewire.sent.some((frame) => frame.type === "resume"),
    );
    panel.dispose();
  }

  {
    const { panel, wire } = resumedPanel("t4", [CONVERSATION]);
    wire.message({ type: "agent_event", index: 0, event: { kind: "user_message", section: "chat", turn: 0, content: "hello" } });
    wire.message({ type: "agent_event", index: 1, event: { kind: "awaiting_input", section: "chat", turn: 0, content: "" } });
    wire.message({ type: "session_ended", session: "c3d4", message: "replay diverged" });
    const hadPopup = panel.element.querySelector(".ws-chat-error") !== null;
    panel.retry();
    const reopened = isDeepStrictEqual(wire.sent.at(-1), { type: "resume", session: "c3d4" });
    wire.message(acknowledgment);
    wire.message({ type: "agent_event", index: 0, event: { kind: "user_message", section: "chat", turn: 0, content: "hello" } });
    wire.message({ type: "agent_event", index: 1, event: { kind: "awaiting_input", section: "chat", turn: 0, content: "" } });
    const live =
      hadPopup &&
      panel.service.started === true &&
      panel.service.items.every((item) => item.kind !== "error") &&
      panel.element.querySelector(".ws-chat-error") === null &&
      panel.service.respond("hi") &&
      wire.sent.at(-1)?.type === "input_response";
    wire.onclose?.();
    panel.service.wire.connect();
    const rewire = fakeSockets.at(-1);
    rewire.open();
    check(
      "a released tab picked again resumes its chat in place with its replay, clears its error popup, sends again, and reattaches on reconnect",
      reopened &&
      live &&
      panel.sessionId() === "c3d4" &&
      isDeepStrictEqual(rewire.sent, [{ type: "resume", session: "c3d4" }]),
    );
    panel.dispose();
  }

  {
    const { panel, wire } = resumedPanel("t4b", [CONVERSATION]);
    wire.message({ type: "session_ended", session: "c3d4", message: "replay diverged" });
    const buttonsBefore = [...panel.element.querySelectorAll(".ws-agent-menu__launch")];
    panel.retry();
    const disabledWhileResuming =
      buttonsBefore.length > 0 &&
      [...panel.element.querySelectorAll(".ws-agent-menu__launch")].every((button) => button.disabled);
    wire.message({ type: "error", message: "the conversation's journal could not be resumed" });
    const reenabledAfterRefusal = [...panel.element.querySelectorAll(".ws-agent-menu__launch")].every(
      (button) => !button.disabled,
    );
    const releasedAgain = panel.sessionId() === null;
    panel.retry();
    check(
      "a refused retry of a released tab disables the menu while resuming, re-enables it on refusal, and can be retried",
      disabledWhileResuming &&
      reenabledAfterRefusal &&
      releasedAgain &&
      wire.sent.filter((frame) => frame.type === "resume").length === 3,
    );
    panel.dispose();
  }

  {
    const { panel, wire } = resumedPanel("t4c", [CONVERSATION]);
    wire.message({ type: "session_ended", session: "c3d4", message: "replay diverged" });
    const buttonsBefore = [...panel.element.querySelectorAll(".ws-agent-menu__launch")];
    wire.onclose?.();
    panel.retry();
    panel.service.wire.connect();
    const rewire = fakeSockets.at(-1);
    rewire.open();
    rewire.message(agentsFrame([CONVERSATION]));
    const disabledWhileResuming =
      buttonsBefore.length > 0 &&
      [...panel.element.querySelectorAll(".ws-agent-menu__launch")].every((button) => button.disabled);
    check(
      "a retry of a released tab while its socket is down disables the menu through reconnect's agents frame and resumes on the reconnect",
      disabledWhileResuming && isDeepStrictEqual(rewire.sent, [{ type: "resume", session: "c3d4" }]),
    );
    panel.dispose();
  }

  {
    const { panel, wire } = resumedPanel("t5", [CONVERSATION]);
    wire.message({ type: "session_ended", session: "c3d4", message: "replay diverged" });
    const sent = panel.deleteConversation();
    wire.message({ type: "discarded", session: "c3d4" });
    wire.message(agentsFrame([]));
    check(
      "deleting the chat of a released tab goes through that tab, and its discard ack starts a new chat there",
      sent &&
      wire.sent.some((frame) => isDeepStrictEqual(frame, { type: "discard", session: "c3d4" })) &&
      isDeepStrictEqual(wire.sent.at(-1), { type: "launch", agent: "chat" }),
    );
    panel.dispose();
  }

  {
    const refusal = "agent sessions need a usable gateway binding; check the gateway base URL and key";
    const { panel, wire } = resumedPanel("t5b", [CONVERSATION]);
    document.body.appendChild(panel.element);
    wire.message({ type: "agent_event", index: 0, event: { kind: "awaiting_input", section: "chat", turn: 0, content: "" } });
    panel.deleteConversation();
    wire.message({ type: "discarded", session: "c3d4" });
    wire.message(agentsFrame([]));
    const launched = isDeepStrictEqual(wire.sent.at(-1), { type: "launch", agent: "chat" });
    wire.message({ type: "error", message: refusal });
    check(
      "a refused new chat after the tab's own delete leaves the tab released, its composer off, and the launchers with the server's message",
      launched &&
      panel.sessionId() === null &&
      panel.service.started === false &&
      panel.element.querySelector(".ws-agent-menu__error")?.textContent === refusal,
    );
    panel.element.remove();
    panel.dispose();
  }

  {
    const { panel, wire } = resumedPanel("t5c", [CONVERSATION]);
    panel.deleteConversation();
    wire.message({ type: "discarded", session: "c3d4" });
    wire.message(agentsFrame([]));
    wire.onclose?.();
    panel.service.wire.connect();
    const rewire = fakeSockets.at(-1);
    rewire.open();
    const resumedDeleted = rewire.sent.some((frame) => frame.type === "resume");
    rewire.message(agentsFrame([]));
    check(
      "a new chat after the tab's own delete that a socket drop lost is launched again on the next connection, and the deleted chat is not resumed",
      !resumedDeleted && isDeepStrictEqual(rewire.sent, [{ type: "launch", agent: "chat" }]),
    );
    panel.dispose();
  }

  {
    const { panel, wire } = resumedPanel("t6", [CONVERSATION, OTHER]);
    const watched = [];
    const watching = panel.watchChats((chats) => watched.push(chats.map((chat) => chat.session)));
    panel.discardChat(OTHER.session);
    const hidden = panel.chats().map((chat) => chat.session);
    wire.message({ type: "discard_refused", session: OTHER.session, message: "busy", released: false });
    const shownAgain = panel.chats().length === 2;
    const watchedAfterRefusal = watched.slice();
    watching.dispose();
    panel.discardChat(OTHER.session);
    wire.onclose?.();
    panel.service.wire.connect();
    const rewire = fakeSockets.at(-1);
    rewire.open();
    rewire.message(agentsFrame([CONVERSATION, OTHER]));
    const lostShown = panel.chats().length === 2;
    panel.deleteConversation();
    check(
      "a chat whose delete the tab sent is left out of its chats until the delete is refused or a later connection's list still names it, and the tab's own delete leaves out its own chat",
      isDeepStrictEqual(hidden, [CONVERSATION.session]) &&
      shownAgain &&
      isDeepStrictEqual(watchedAfterRefusal, [[CONVERSATION.session, OTHER.session]]) &&
      lostShown &&
      isDeepStrictEqual(
        panel.chats().map((chat) => chat.session),
        [OTHER.session],
      ),
    );
    panel.dispose();
  }

  {
    const kept = "the conversation's journal could not be removed";
    const { panel, wire } = resumedPanel("t2", [CONVERSATION]);
    wire.message({ type: "agent_session", session: "c3d4", agent: "chat" });
    wire.message({
      type: "agent_event",
      index: 0,
      event: { kind: "awaiting_input", section: "chat", turn: 0, content: "" },
    });
    const startedBefore = panel.service.started;
    toasts.length = 0;
    panel.deleteConversation();
    wire.message({ type: "discard_refused", session: "c3d4", message: kept, released: true });
    const folded = panel.service.items.some(
      (item) => item.kind === "error" && JSON.stringify(item).includes(kept),
    );
    wire.onclose?.();
    panel.service.wire.connect();
    const rewire = fakeSockets.at(-1);
    rewire.open();
    check(
      "a delete refused after the server stopped the tab's own chat releases the tab like a refused reconnect: the message in its transcript, no toast, the composer off, no chat claimed, and no resume on the next connection",
      folded &&
      toasts.length === 0 &&
      startedBefore &&
      panel.service.started === false &&
      panel.sessionId() === null &&
      panel.lastSession() === "c3d4" &&
      !rewire.sent.some((frame) => frame.type === "resume"),
    );
    panel.dispose();
  }

  {
    const kept = "the conversation's journal could not be removed";
    const { panel, wire } = openPanel({ instance: "t2b", session: "c3d4" }, () => false, {}, false);
    wire.message(agentsFrame([CONVERSATION]));
    wire.message(acknowledgment);
    wire.message({
      type: "agent_event",
      index: 0,
      event: { kind: "awaiting_input", section: "chat", turn: 0, content: "" },
    });
    toasts.length = 0;
    panel.deleteConversation();
    wire.message({ type: "discard_refused", session: "c3d4", message: kept, released: true });
    check(
      "a released delete refusal on a hidden tab still shows the error as a toast",
      isDeepStrictEqual(toasts, [[kept, "error"]]) &&
      panel.service.started === false &&
      panel.sessionId() === null,
    );
    panel.dispose();
  }

  {
    const { panel, wire } = openPanel({ instance: "v", session: "c3d4" });
    wire.message(agentsFrame([CONVERSATION]));
    panel.deleteConversation();
    wire.message(acknowledgment);
    wire.message({ type: "discarded", session: "c3d4" });
    wire.message(agentsFrame([]));
    check(
      "deleting a chat whose resume still waits starts one new chat, not two",
      isDeepStrictEqual(wire.sent, [
        { type: "resume", session: "c3d4" },
        { type: "discard", session: "c3d4" },
        { type: "launch", agent: "chat" },
      ]),
    );
    panel.dispose();
  }

  {
    const { panel, wire } = resumedPanel("w", [CONVERSATION]);
    panel.deleteConversation();
    const again = panel.deleteConversation();
    const discards = wire.sent.filter((frame) => frame.type === "discard").length;
    wire.onclose?.();
    const keptAcrossTheDrop = panel.deleting?.session === "c3d4";
    wire.open();
    wire.message(acknowledgment);
    check(
      "a second delete of a chat being deleted sends nothing, a socket drop keeps the pending delete, and the chat's reattach shows it never happened",
      again && discards === 1 && keptAcrossTheDrop && panel.deleting === null,
    );
    panel.dispose();
  }

  {
    const { panel, wire } = openPanel({ instance: "w1", session: "c3d4" });
    wire.message(agentsFrame([CONVERSATION]));
    wire.message({ type: "error", message: "refused" });
    panel.deleteConversation();
    wire.onclose?.();
    panel.service.wire.connect();
    const rewire = fakeSockets.at(-1);
    rewire.open();
    rewire.message(agentsFrame([CONVERSATION]));
    panel.deleteConversation();
    check(
      "a delete that a socket drop may have lost is sent again by a Delete on the next connection",
      isDeepStrictEqual(
        rewire.sent.filter((frame) => frame.type === "discard"),
        [{ type: "discard", session: "c3d4" }],
      ),
    );
    panel.dispose();
  }

  {
    const { panel, wire } = resumedPanel("w2", [CONVERSATION]);
    panel.deleteConversation();
    wire.onclose?.();
    panel.service.wire.connect();
    const rewire = fakeSockets.at(-1);
    rewire.open();
    rewire.message(agentsFrame([]));
    rewire.message({ type: "error", message: "no unfinished conversation has this id" });
    const menuless = menuOf(panel) === null;
    rewire.message({ type: "agent_session", session: "g7h8", agent: "chat" });
    check(
      "a delete that lands while the socket is down starts a new chat in its place on the reconnect, and the deleted chat's refused reattach shows no menu",
      menuless &&
      panel.deleting === null &&
      panel.sessionId() === "g7h8" &&
      isDeepStrictEqual(rewire.sent, [
        { type: "resume", session: "c3d4" },
        { type: "launch", agent: "chat" },
      ]),
    );
    panel.dispose();
  }

  {
    const refusal = "agent sessions need a usable gateway binding; check the gateway base URL and key";
    const { panel, wire } = resumedPanel("w3", [CONVERSATION]);
    panel.deleteConversation();
    wire.onclose?.();
    panel.service.wire.connect();
    const rewire = fakeSockets.at(-1);
    rewire.open();
    rewire.message(agentsFrame([]));
    rewire.onclose?.();
    panel.service.wire.connect();
    const third = fakeSockets.at(-1);
    third.open();
    third.message(agentsFrame([]));
    third.message({ type: "error", message: "no unfinished conversation has this id" });
    third.message({ type: "error", message: refusal });
    check(
      "a new chat sent again after a drop lost the deleted chat's reattach refusal shows its own refusal with the launchers",
      isDeepStrictEqual(third.sent, [
        { type: "resume", session: "c3d4" },
        { type: "launch", agent: "chat" },
      ]) && panel.element.querySelector(".ws-agent-menu__error")?.textContent === refusal,
    );
    panel.dispose();
  }

  {
    const { panel, wire } = resumedPanel("delete-reconnect-still-alive", [CONVERSATION]);
    panel.deleteConversation();
    wire.onclose?.();
    panel.service.wire.connect();
    const rewire = fakeSockets.at(-1);
    rewire.open();
    rewire.message(agentsFrame([]));
    const sentBeforeResumeReply = [...rewire.sent];
    rewire.message(acknowledgment);
    check(
      "a reconnect while deleting waits for the in-flight resume instead of pipelining launch behind it when resumable omits the session",
      isDeepStrictEqual(sentBeforeResumeReply, [{ type: "resume", session: "c3d4" }]) &&
      isDeepStrictEqual(rewire.sent, [{ type: "resume", session: "c3d4" }]) &&
      panel.deleting === null &&
      panel.sessionId() === "c3d4",
    );
    panel.dispose();
  }

  {
    const { panel, wire } = refusedPanel("w4");
    otherButton(panel, "research")?.click();
    const launched = isDeepStrictEqual(wire.sent.at(-1), { type: "launch", agent: "research" });
    wire.message(agentsFrame([CONVERSATION]));
    const held = otherButton(panel, "research")?.disabled === true;
    wire.onclose?.();
    panel.service.wire.connect();
    const rewire = fakeSockets.at(-1);
    rewire.open();
    rewire.message(agentsFrame([CONVERSATION]));
    check(
      "a launch picked from the launchers keeps them off while its connection lasts, and a socket drop that lost it turns them back on, sends nothing by itself, and leaves the tab's chat claimed",
      launched &&
      held &&
      otherButton(panel, "research")?.disabled === false &&
      rewire.sent.length === 0 &&
      panel.sessionId() === "c3d4",
    );
    panel.dispose();
  }

  {
    const refusal = "no unfinished conversation has this id";
    const { panel, wire } = resumedPanel("x", [CONVERSATION]);
    document.body.appendChild(panel.element);
    panel.view.element.tabIndex = -1;
    panel.view.element.focus();
    wire.onclose?.();
    panel.service.respond("sent while the socket is down");
    const keptTranscript = menuOf(panel) === null;
    wire.open();
    wire.message({ type: "error", message: refusal });
    check(
      "a send during a reconnect keeps the transcript, and a refused reconnect of a tab with nothing to keep shows the agent menu with the server's message, focuses it, and holds nothing",
      keptTranscript &&
      panel.element.querySelector(".ws-agent-menu__error")?.textContent === refusal &&
      menuOf(panel)?.contains(document.activeElement) === true &&
      panel.sessionId() === null,
    );
    panel.element.remove();
    panel.dispose();
  }

  {
    const refusal = "no unfinished conversation has this id";
    const { panel, wire } = resumedPanel("y", [CONVERSATION]);
    wire.message({
      type: "agent_event",
      index: 0,
      event: { kind: "user_message", section: "chat", turn: 0, content: "What do the notes say?" },
    });
    wire.onclose?.();
    wire.open();
    wire.message({ type: "error", message: refusal });
    const last = panel.service.items.at(-1);
    const sent = wire.sent.length;
    wire.onclose?.();
    wire.open();
    check(
      "a refused reconnect of a tab with a transcript keeps it with the server's message, stops taking input, holds no chat, and resumes nothing on the next reconnect",
      menuOf(panel) === null &&
      last?.kind === "error" &&
      last.message === refusal &&
      panel.service.started === false &&
      panel.sessionId() === null &&
      panel.released === true &&
      wire.sent.length === sent,
    );
    panel.dispose();
  }

  {
    const { panel } = refusedPanel("j");
    document.body.appendChild(panel.element);
    panel.focusInput();
    check(
      "a tab showing the menu is not empty and focuses the menu",
      panel.isEmpty() === false && menuOf(panel)?.contains(document.activeElement) === true,
    );
    let hidden = 0;
    panel.view.toggleVoiceInput = () => (hidden += 1);
    panel.view.openModeMenu = () => (hidden += 1);
    panel.view.openModelMenu = () => (hidden += 1);
    panel.toggleVoiceInput();
    panel.openModeMenu();
    panel.openModelMenu();
    check("voice input and the mode and model menus leave the hidden composer alone", hidden === 0);
    panel.element.remove();
    panel.dispose();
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
    const refusal = "agent sessions need a usable gateway binding; check the gateway base URL and key";
    const { panel, wire, updates } = openPanel(
      { instance: "k", session: "c3d4" },
      () => false,
      {},
      false,
    );
    document.body.appendChild(panel.element);
    panel.view.element.tabIndex = -1;
    panel.view.element.focus();
    wire.message(agentsFrame([CONVERSATION]));
    wire.message({ type: "error", message: refusal });
    check(
      "a restored tab whose resume is refused shows the launchers with the server's message, focused, keeps its params, and still claims its chat",
      isDeepStrictEqual(wire.sent, [{ type: "resume", session: "c3d4" }]) &&
      panel.element.querySelector(".ws-agent-menu__error")?.textContent === refusal &&
      otherButton(panel, "chat")?.disabled === false &&
      document.activeElement === otherButton(panel, "chat") &&
      updates.length === 0 &&
      panel.sessionId() === "c3d4",
    );
    const shown = toasts.length;
    wire.message({ type: "discard_refused", session: "c3d4", message: "busy", released: false });
    check(
      "a refused delete through a tab that is not shown is a toast, not a line in its hidden menu",
      isDeepStrictEqual(toasts.slice(shown), [["busy", "error"]]),
    );
    panel.retry();
    check(
      "a retry of that tab sends its resume again",
      isDeepStrictEqual(wire.sent, [
        { type: "resume", session: "c3d4" },
        { type: "resume", session: "c3d4" },
      ]),
    );
    panel.element.remove();
    panel.dispose();
  }

  {
    const revealed = [];
    const { panel, wire } = openPanel({ instance: "p", session: "c3d4" }, (session) => {
      revealed.push(session);
      return true;
    });
    wire.message(agentsFrame([CONVERSATION]));
    check(
      "a restored tab whose conversation another tab holds closes without revealing that tab",
      isDeepStrictEqual([revealed, wire.sent], [["c3d4"], []]),
    );
    panel.dispose();
  }

  {
    const { panel, wire } = openPanel({ instance: "r", session: "c3d4" });
    wire.message(agentsFrame([CONVERSATION]));
    wire.message(acknowledgment);
    check(
      "a resumed tab stays non-empty after agent_session before its first replayed event lands",
      panel.isEmpty() === false,
    );
    panel.dispose();
  }

  {
    const { panel, wire } = refusedPanel("n");
    document.body.appendChild(panel.element);
    panel.focusInput();
    let composerFocus = 0;
    panel.view.focusInput = () => {
      composerFocus += 1;
    };
    wire.message(acknowledgment);
    check(
      "a session acknowledged while the menu holds the focus hands it to the composer",
      composerFocus === 1 && menuOf(panel) === null,
    );
    panel.element.remove();
    panel.dispose();
  }

  {
    const closed = [];
    const { panel, wire } = openPanel({ instance: "rel", session: "c3d4" }, undefined, {
      show: () => undefined,
      remove: () => false,
      closeIfOthers: (except) => {
        closed.push(except);
        return true;
      },
    });
    wire.message(agentsFrame([CONVERSATION]));
    wire.message({ type: "agent_session", session: "c3d4", agent: "chat" });
    wire.message({ type: "session_ended", session: "c3d4", message: "diverged" });
    panel.deleteConversation();
    wire.onclose?.();
    panel.service.wire.connect();
    const rewire = fakeSockets.at(-1);
    rewire.open();
    rewire.message(agentsFrame([CONVERSATION]));
    rewire.message(agentsFrame([]));
    check(
      "a dropped delete on a released tab clears deleting after reconnect when the session is still listed",
      closed.length === 0 && !rewire.sent.some((frame) => frame.type === "launch"),
    );
    panel.dispose();
  }

  {
    const { panel, wire } = openPanel({ instance: "dup", session: "c3d4" }, () => true);
    wire.message(agentsFrame([CONVERSATION]));
    wire.message({ type: "agent_session", session: "c3d4", agent: "chat" });
    wire.message({ type: "session_ended", session: "c3d4", message: "diverged" });
    panel.retry();
    panel.closeConversation();
    check(
      "retrying a released duplicate tab keeps it released so closing sends no close frame",
      !wire.sent.some((frame) => frame.type === "close") &&
      !wire.sent.some((frame) => frame.type === "resume"),
    );
    panel.dispose();
  }

  {
    const { panel, wire } = openPanel({ instance: "inflight", session: "c3d4" });
    wire.message(agentsFrame([CONVERSATION]));
    wire.message(agentsFrame([OTHER]));
    wire.message(acknowledgment);
    check(
      "a list push omitting a resuming chat while resume is in flight sends no launch and keeps the resumed state",
      isDeepStrictEqual(wire.sent, [{ type: "resume", session: "c3d4" }]) &&
      panel.isEmpty() === false,
    );
    panel.dispose();
  }

  {
    const { panel } = resumedPanel("d3", [CONVERSATION]);
    const listed = panel.listChats();
    panel.dispose();
    check(
      "disposing a panel while listChats waits settles with the last known list and clears its timer",
      isDeepStrictEqual(await listed, [CONVERSATION]),
    );
  }

  {
    const closing = [];
    const { panel, wire } = resumedPanel("inflight-delete", [CONVERSATION, OTHER], {
      closeIfOthers: (except) => closing.push(except) > 0,
    });
    toasts.length = 0;
    panel.deleteConversation();
    wire.message(agentsFrame([OTHER]));
    const prematureClose = closing.length > 0;
    const prematureLaunch = wire.sent.some((frame) => frame.type === "launch");
    wire.message({ type: "discard_refused", session: "c3d4", message: "busy", released: false });
    check(
      "an agents list omitting the session while discard waits on the same connection neither closes the tab nor launches, and a subsequent refusal still lands",
      !prematureClose &&
      !prematureLaunch &&
      isDeepStrictEqual(toasts, [["busy", "error"]]),
    );
    panel.dispose();
  }

  {
    const { panel, wire } = openPanel({ instance: "menu-other-discard", session: "c3d4" });
    document.body.appendChild(panel.element);
    wire.message(agentsFrame([CONVERSATION, OTHER]));
    wire.message({ type: "error", message: "resume failed" });
    panel.element.querySelector(".ws-agent-menu__launch")?.click();
    const disabledDuringLaunch =
      panel.element.querySelector(".ws-agent-menu__launch")?.disabled === true;
    toasts.length = 0;
    panel.discardChat(OTHER.session);
    wire.message({
      type: "discard_refused",
      session: OTHER.session,
      message: "other busy",
      released: false,
    });
    const stillDisabled =
      panel.element.querySelector(".ws-agent-menu__launch")?.disabled === true;
    const errorLine = panel.element.querySelector(".ws-agent-menu__error");
    check(
      "a refused discard of an unrelated chat while the panel shows its launch menu toasts without resetting the menu or overwriting its error",
      disabledDuringLaunch &&
      stillDisabled &&
      errorLine?.hidden === true &&
      errorLine.textContent === "resume failed" &&
      isDeepStrictEqual(toasts, [["other busy", "error"]]),
    );
    panel.element.remove();
    panel.dispose();
  }

  {
    const { panel, wire } = resumedPanel("release-notifies", [CONVERSATION]);
    const seen = [];
    const watch = panel.watchChats(() => {
      seen.push(panel.sessionId());
    });
    panel.deleteConversation();
    wire.message({
      type: "discard_refused",
      session: CONVERSATION.session,
      message: "still stopping",
      released: true,
    });
    watch.dispose();
    check(
      "releasing a panel via discard_refused notifies chat listeners once after sessionId clears",
      isDeepStrictEqual(seen, [null]),
    );
    panel.dispose();
  }

  {
    const { panel, wire } = resumedPanel("manual-launch-retry", [CONVERSATION]);
    wire.message({
      type: "session_ended",
      session: CONVERSATION.session,
      message: "run stopped",
    });
    otherButton(panel, "research")?.click();
    const sentBeforeRetry = wire.sent.length;
    const claimedDuringLaunch = panel.lastSession() !== null || panel.sessionId() !== null;
    panel.retry();
    check(
      "an in-flight manual launch from a released tab's agent menu unclaims the released session and ignores retry",
      !claimedDuringLaunch &&
      wire.sent.length === sentBeforeRetry &&
      isDeepStrictEqual(wire.sent.at(-1), { type: "launch", agent: "research" }),
    );
    panel.dispose();
  }

  {
    const { panel, wire } = resumedPanel("retry-down", [CONVERSATION]);
    wire.message({
      type: "session_ended",
      session: CONVERSATION.session,
      message: "run stopped",
    });
    wire.onclose?.();
    panel.retry();
    const menuEnabled = otherButton(panel, "chat")?.disabled === false;
    const stillUnclaimed = panel.sessionId() === null;
    panel.service.wire.connect();
    const rewire = fakeSockets.at(-1);
    rewire.open();
    check(
      "retrying a released tab while the socket is down keeps the session unclaimed, leaves the agent menu enabled, and sends no resume before the reconnect's agents frame",
      menuEnabled && stillUnclaimed && rewire.sent.length === 0,
    );
    panel.dispose();
  }

  {
    const { panel, wire } = openPanel({ instance: "delete-busy-menu", session: "c3d4" }, () => false, {}, false);
    wire.message(agentsFrame([CONVERSATION]));
    wire.message(acknowledgment);
    wire.message({
      type: "session_ended",
      session: CONVERSATION.session,
      message: "run stopped",
    });
    toasts.length = 0;
    panel.deleteConversation();
    const disabledDuringDelete =
      otherButton(panel, "research")?.disabled === true &&
      otherButton(panel, "chat")?.disabled === true;
    otherButton(panel, "research")?.click();
    const launchedDuringDelete = wire.sent.some((frame) => frame.type === "launch");
    wire.message({
      type: "discard_refused",
      session: CONVERSATION.session,
      message: "busy",
      released: false,
    });
    const reenabledAfterRefusal = otherButton(panel, "research")?.disabled === false;
    check(
      "deleting a released tab disables its agent menu against manual launches and re-enables it on a hidden tab's refusal",
      disabledDuringDelete &&
      !launchedDuringDelete &&
      reenabledAfterRefusal &&
      isDeepStrictEqual(toasts, [["busy", "error"]]),
    );
    panel.dispose();
  }

  {
    const { panel, wire } = resumedPanel("discard-absent", [CONVERSATION]);
    panel.discardChat("already-gone");
    const whileInFlight = panel.isDiscarding("already-gone");
    wire.message({ type: "discarded", session: "already-gone" });
    const afterAbsentDiscarded = panel.isDiscarding("already-gone");
    panel.discardChat(CONVERSATION.session);
    wire.message({ type: "discarded", session: CONVERSATION.session });
    const stillHiddenBeforeAgents = panel.isDiscarding(CONVERSATION.session);
    wire.message(agentsFrame([]));
    const clearedAfterAgents = panel.isDiscarding(CONVERSATION.session);
    check(
      "discarded clears discarding state immediately for an unlisted session while keeping a listed session hidden until the next agents frame",
      whileInFlight === true &&
      afterAbsentDiscarded === false &&
      stillHiddenBeforeAgents === true &&
      clearedAfterAgents === false,
    );
    panel.dispose();
  }

  {
    const { panel, wire } = resumedPanel("retry-down-vanished", [CONVERSATION]);
    wire.message({
      type: "agent_event",
      index: 0,
      event: { kind: "user_message", section: "chat", turn: 0, content: "hello" },
    });
    wire.message({
      type: "agent_event",
      index: 1,
      event: { kind: "awaiting_input", section: "chat", turn: 0, content: "" },
    });
    wire.message({ type: "session_ended", session: "c3d4", message: "replay diverged" });
    wire.onclose?.();
    panel.retry();
    panel.service.wire.connect();
    const rewire = fakeSockets.at(-1);
    rewire.open();
    rewire.message(agentsFrame([]));
    check(
      "retrying a released tab while down does not auto-launch and wipe its transcript if the session left resumable before reconnect",
      rewire.sent.length === 0 &&
      panel.service.items.some((item) => item.kind === "user" && item.text === "hello"),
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
