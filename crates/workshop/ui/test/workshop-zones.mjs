// Integration test for the workshop zone registry and file tree
// (src/parts/layout/zones.ts, panel-types.ts, and
// src/parts/workspace/workshop-panel.ts). Bundles the
// modules with esbuild, mounts a real Dockview dock in jsdom against the
// real index.html, and drives the public API. Covers: the agent-session
// and Workshop panels mount through the registry; the agent panel is a
// singleton whose reopen focuses it; every panel renders the generic chip
// tab, the Workshop tree's has no close button, and the agent's opens the
// registry tab menu on right-click; the tree requests
// directory paths from /workspace/tree and never file contents;
// openInZone places panels by affinity and honors per-panel overrides; a
// zone group is rebuilt empty after its last panel closes and the next
// open fills it; tree expansion survives a panel reopen.
// Run: node test/workshop-zones.mjs
import { readFile, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import * as esbuild from "esbuild";
import { JSDOM } from "jsdom";

const uiDir = path.dirname(fileURLToPath(import.meta.url));

// One bundle, one module graph: zones, panel-types, and the tree panel
// share their module state, and dockview comes along for a real dock.
const bundle = await esbuild.build({
  stdin: {
    contents: `
      // The dock lifecycle reads the closed-editor stack through its token;
      // the implementation's module scope self-registers the empty default,
      // so importing it here keeps close/empty-group handling working.
      import "./src/parts/editor/closed-editors.ts";
      // The panel types this test opens register from their contributions.
      import "./src/parts/workspace/workspace.contribution.ts";
      import "./src/parts/editor/editor.contribution.ts";
      import "./src/parts/agent/agent.contribution.ts";
      // Close and Close Others, the tab menu's rows.
      import "./src/parts/layout/layout.contribution.ts";
      export { createDockview, themeDark } from "dockview";
      export { Commands } from "@workshop/platform/command-registry";
      export { createAgentPaneHeader } from "./src/parts/agent/agent-pane-header.ts";
      export {
        groupOfZone,
        initZones,
        openInZone,
        panelIdFor,
        leftZonePreferredWidth,
        rightZonePreferredWidth,
        setZoneOverride,
        zoneOfPanel,
      } from "./src/parts/layout/zones.ts";
      export { createPanelComponent, createPanelTabComponent, isPanelType, PANEL_TAB } from "./src/parts/layout/panel-types.ts";
    `,
    resolveDir: path.join(uiDir, ".."),
    loader: "ts",
  },
  bundle: true,
  write: false,
  format: "esm",
  platform: "browser",
  target: "es2022",
  logLevel: "silent",
  // The modules under test import their colocated CSS; strip it - the
  // test drives only the JS, and jsdom applies no stylesheets anyway.
  loader: { ".css": "empty" },
});

const html = await readFile(path.join(uiDir, "..", "index.html"), "utf8");
const dom = new JSDOM(html, { url: "http://127.0.0.1:7910/", pretendToBeVisual: true });
const { window } = dom;

// The same layout stubs the smoke test installs: jsdom has no layout.
window.matchMedia =
  window.matchMedia ||
  (() => ({
    matches: false,
    media: "",
    addEventListener() { },
    removeEventListener() { },
    addListener() { },
    removeListener() { },
    dispatchEvent: () => false,
  }));
window.ResizeObserver = class {
  observe() { }
  unobserve() { }
  disconnect() { }
};
window.IntersectionObserver = class {
  observe() { }
  unobserve() { }
  disconnect() { }
  takeRecords() {
    return [];
  }
};
window.Element.prototype.scrollTo = () => { };
window.HTMLElement.prototype.scrollIntoView = () => { };

// Opening a file mounts a real CodeMirror editor; jsdom has no
// layout, so Range and element measurement get zero-rect shims. The test
// never asserts editor geometry.
const zeroRect = () => ({
  x: 0, y: 0, top: 0, left: 0, right: 0, bottom: 0, width: 0, height: 0,
  toJSON: () => ({}),
});
window.Range.prototype.getBoundingClientRect = zeroRect;
window.Range.prototype.getClientRects = () => ({
  length: 0,
  item: () => null,
  [Symbol.iterator]: [][Symbol.iterator],
});
window.HTMLElement.prototype.getClientRects = function getClientRects() {
  return { length: 0, item: () => null, [Symbol.iterator]: [][Symbol.iterator] };
};

// A scripted workspace API. The roots listing answers one directory;
// expanding it returns a folder and two files (folders first, as the
// server orders them). /workspace/file serves a small text per path so
// the step-14 editor panels can load; any other route rejects, so an
// unexpected request fails the test loudly.
const calls = [];
const ROOT = "C:\\project";
const LISTINGS = new Map([
  [
    null,
    { path: null, entries: [{ name: "project", path: ROOT, kind: "directory", size: 0, modified_ms: 100, exists: true }] },
  ],
  [
    ROOT,
    {
      path: ROOT,
      entries: [
        { name: "src", path: `${ROOT}\\src`, kind: "directory", size: 0, modified_ms: 100, exists: true },
        { name: "a.txt", path: `${ROOT}\\a.txt`, kind: "file", size: 3, modified_ms: 100, exists: true },
        { name: "b.txt", path: `${ROOT}\\b.txt`, kind: "file", size: 3, modified_ms: 100, exists: true },
      ],
    },
  ],
  // "broken" has no listing: expanding it exercises the fetch-failure path.
  [
    `${ROOT}\\src`,
    {
      path: `${ROOT}\\src`,
      entries: [
        { name: "broken", path: `${ROOT}\\src\\broken`, kind: "directory", size: 0, modified_ms: 100, exists: true },
      ],
    },
  ],
]);
globalThis.fetch = async (url) => {
  calls.push(url);
  if (typeof url === "string" && url.startsWith("/workspace/file")) {
    const pathParam = new URL(url, "http://127.0.0.1:7910").searchParams.get("path");
    if (pathParam !== null && pathParam.startsWith(ROOT)) {
      return {
        ok: true,
        status: 200,
        json: async () => ({
          path: pathParam,
          size: 7,
          token: "t100",
          text: `text of ${pathParam}`,
        }),
      };
    }
  }
  if (typeof url === "string" && url.startsWith("/workspace/tree")) {
    const query = url.includes("?") ? new URL(url, "http://127.0.0.1:7910").searchParams : null;
    const pathParam = query ? query.get("path") : null;
    const key = pathParam === null || pathParam === "" ? null : pathParam;
    if (LISTINGS.has(key)) {
      return { ok: true, status: 200, json: async () => LISTINGS.get(key) };
    }
  }
  throw new Error(`unexpected fetch in the workshop-zones test: ${url}`);
};

for (const key of [
  "document",
  "navigator",
  "location",
  "localStorage",
  "Window",
  "HTMLElement",
  "HTMLTemplateElement",
  "Node",
  "Element",
  "Event",
  "CustomEvent",
  "MutationObserver",
  "Option",
  "DOMParser",
  "ResizeObserver",
  "IntersectionObserver",
  "getComputedStyle",
  "requestAnimationFrame",
  "cancelAnimationFrame",
]) {
  if (!(key in globalThis) && key in window) {
    globalThis[key] = window[key];
  }
}
globalThis.Event = window.Event;
globalThis.CustomEvent = window.CustomEvent;
globalThis.window = window;
globalThis.document = window.document;

// The agent panel composes an AgentSocket on init; a scripted stand-in
// that the tests open and drive frame by frame keeps the panel inert
// until then, so the placement checks run without the agent wire.
const agentSockets = [];
globalThis.WebSocket = class {
  static CONNECTING = 0;
  static OPEN = 1;
  static CLOSING = 2;
  static CLOSED = 3;
  readyState = 0;
  sent = [];
  constructor() {
    agentSockets.push(this);
  }
  send(data) {
    this.sent.push(JSON.parse(data));
  }
  close() { }
};

// The bundle includes all of dockview, so it is far too large for a data
// URL (a failure would print the whole megabyte-long URL). Import from a
// temp file instead, which also keeps stack traces readable.
const bundlePath = path.join(os.tmpdir(), "workshop-zones-test.mjs");
await writeFile(bundlePath, bundle.outputFiles[0].text);
const {
  createDockview,
  themeDark,
  Commands,
  createAgentPaneHeader,
  groupOfZone,
  initZones,
  openInZone,
  panelIdFor,
  leftZonePreferredWidth,
  rightZonePreferredWidth,
  setZoneOverride,
  zoneOfPanel,
  createPanelComponent,
  createPanelTabComponent,
  isPanelType,
  PANEL_TAB,
} = await import(pathToFileURL(bundlePath).href);

const failures = [];
function check(name, condition) {
  if (!condition) failures.push(name);
}

// Lets the async fetch/render chains run to completion.
async function flush() {
  for (let i = 0; i < 5; i++) {
    await new Promise((resolve) => setTimeout(resolve, 0));
  }
}

function rowByText(text) {
  return [...window.document.querySelectorAll(".ws-workshop-tree__row")].find(
    (row) => row.textContent === text,
  );
}

const treeCalls = () => calls.filter((url) => url.startsWith("/workspace/tree"));
const fileCalls = () => calls.filter((url) => url.startsWith("/workspace/file"));

// The dock, wired exactly as main.ts wires it.
const dock = createDockview(window.document.getElementById("dock"), {
  createComponent: createPanelComponent,
  createTabComponent: createPanelTabComponent,
  createRightHeaderActionComponent: createAgentPaneHeader,
  defaultTabComponent: PANEL_TAB,
  theme: themeDark,
  disableFloatingGroups: true,
  hideBorders: true,
  locked: false,
  noPanelsOverlay: "emptyGroup",
});
initZones(dock);

// --- Boot: the agent session and the Workshop mount through the registry ---

const agentPanel = openInZone("agent", {});
const treePanel = openInZone("tree", {});
await flush();

check("boot opens exactly the agent and tree panels", dock.panels.length === 2);
check("the agent panel mounts its session surface", !!window.document.querySelector("#dock .ws-agent-panel"));
check("the Workshop tree panel mounts", !!window.document.querySelector("#dock .ws-workshop-tree"));
check("the agent opens in the right zone", zoneOfPanel(agentPanel) === "right");
check("the tree opens in the left zone", zoneOfPanel(treePanel) === "left");
check("boot renders two zone groups", dock.groups.length === 2);
check(
  "reopening a singleton panel activates it instead of duplicating",
  openInZone("tree", {}) === treePanel && dock.panels.length === 2,
);

// --- Each zone's group carries its zone name ----------------------------------

check(
  "the agent's group is stamped as the right zone",
  agentPanel.group.element.dataset.wsZone === "right",
);
check(
  "the tree's group is stamped as the left zone",
  treePanel.group.element.dataset.wsZone === "left",
);

// --- The right group's header: New Agent, Chat History, More Actions, Close --------

const paneHeader = agentPanel.group.element.querySelector(".ws-pane-header");
const headerButtons = [...(paneHeader?.querySelectorAll(".ws-pane-header__button") ?? [])];
check(
  "the right group holds the pane header with four buttons in order",
  headerButtons.map((button) => button.getAttribute("aria-label")).join("|") ===
  "New Agent|Chat History|More Actions...|Close",
);
check(
  "every header button draws a codicon",
  headerButtons.length === 4 && headerButtons.every((button) => button.querySelector("svg") !== null),
);
check(
  "the left group holds the header element too, which the stylesheet shows for the right zone only",
  treePanel.group.element.querySelector(".ws-pane-header") !== null &&
  treePanel.group.element.dataset.wsZone !== "right",
);

// Plus is New Chat Tab, which reuses an empty chat instead of piling up tabs.
headerButtons[0].click();
await flush();
check("New Agent reuses the empty chat rather than opening another", dock.panels.length === 2);

// More Actions opens the pane menu with the group's active chat as its target.
headerButtons[2].click();
const paneMenuLabels = () =>
  [...window.document.querySelectorAll(".ws-window-titlebar__popover")]
    .filter((popover) => !popover.hidden)
    .flatMap((popover) => [...popover.querySelectorAll(".ws-window-titlebar__item-label")])
    .map((label) => label.textContent)
    .join("|");
check(
  `More Actions lists Toggle Chat Pane and the three close rows (got: ${paneMenuLabels()})`,
  paneMenuLabels() === "Toggle Chat Pane|Close Tab|Close Other Tabs|Close All Tabs",
);
window.document.body.dispatchEvent(new window.MouseEvent("pointerdown", { bubbles: true }));
check("an outside press closes the pane menu", paneMenuLabels() === "");

// --- The right zone's sizes -------------------------------------------------------

check("the right zone prefers a quarter of a 1200px dock, floored at 300px", rightZonePreferredWidth(1200) === 300);
check("the right zone prefers a quarter of a 1400px dock, 350px", rightZonePreferredWidth(1400) === 350);
check("the right zone caps its preference at 400px", rightZonePreferredWidth(3000) === 400);
check("the right zone never prefers less than 300px", rightZonePreferredWidth(400) === 300);
check("the left zone prefers a quarter of a 1000px dock, 250px", leftZonePreferredWidth(1000) === 250);
check("the left zone caps its preference at 300px", leftZonePreferredWidth(1200) === 300 && leftZonePreferredWidth(3000) === 300);
check("the left zone never prefers less than 214px", leftZonePreferredWidth(600) === 214 && leftZonePreferredWidth(0) === 214);
dock.layout(1200, 800);
// The floor goes on with the first layout change of a laid-out dock.
agentPanel.group.api.setSize({ width: 320 });
await flush();
check(
  "once the dock is laid out the right zone's width floor is 300px",
  agentPanel.group.minimumWidth === 300 && treePanel.group.minimumWidth !== 300,
);
check("the floor leaves the right zone's width where it was", agentPanel.group.api.width === 320);

// --- Tabs: normal chips, and the tree's has no close button -----------------

const treeTab = treePanel.view.tab.element;
const agentTab = agentPanel.view.tab.element;
check(
  "the tree tab renders the default chip structure",
  treeTab.classList.contains("dv-default-tab") &&
  treeTab.querySelector(".dv-default-tab-content")?.textContent === "Workshop",
);
check("the tree tab has no close button", treeTab.querySelector(".dv-default-tab-action") === null);
check(
  "the agent tab keeps the default closable chip",
  agentTab.classList.contains("dv-default-tab") &&
  agentTab.querySelector(".dv-default-tab-action") !== null,
);
agentTab.dispatchEvent(
  new window.MouseEvent("contextmenu", {
    bubbles: true,
    cancelable: true,
    clientX: 40,
    clientY: 30,
  }),
);
const shownTabMenus = () =>
  [...window.document.querySelectorAll(".ws-window-titlebar__popover")].filter((popover) => !popover.hidden);
const agentTabMenuLabels = [...(shownTabMenus()[0]?.querySelectorAll(".ws-window-titlebar__item-label") ?? [])]
  .map((label) => label.textContent)
  .join(",");
check(
  `right-clicking an agent tab opens the registry tab menu (got: ${agentTabMenuLabels})`,
  agentTabMenuLabels === "Close,Close Others,Rename Chat",
);
// The menu's Rename Chat row opens the rename prompt for the clicked tab.
const renameRow = [...(shownTabMenus()[0]?.querySelectorAll(".ws-window-titlebar__item") ?? [])].find(
  (row) => row.querySelector(".ws-window-titlebar__item-label")?.textContent === "Rename Chat",
);
renameRow?.click();
await flush();
check(
  "the tab menu's Rename Chat row opens the rename prompt, prefilled with the tab's name",
  window.document.querySelector(".ws-chat-rename input")?.value === "New Agent",
);
[...(window.document.querySelector(".ws-chat-rename")?.querySelectorAll("button") ?? [])]
  .find((button) => button.textContent === "Cancel")
  ?.click();
check("Cancel closes the prompt and renames nothing", window.document.querySelector(".ws-chat-rename") === null);
window.document.body.dispatchEvent(new window.MouseEvent("pointerdown", { bubbles: true }));
check("an outside pointer closes the agent tab menu", shownTabMenus().length === 0);
treeTab.dispatchEvent(new window.MouseEvent("contextmenu", { bubbles: true, cancelable: true }));
check("right-clicking the tree tab opens no menu", shownTabMenus().length === 0);
treePanel.api.setTitle("Renamed");
check(
  "the tree tab follows title changes",
  treeTab.querySelector(".dv-default-tab-content")?.textContent === "Renamed",
);
treePanel.api.setTitle("Workshop");

// --- The agent session is a singleton: reopening focuses it ----------------

check("a new agent tab is titled New Agent", agentPanel.title === "New Agent");
check("the agent panel keys by its type name", panelIdFor("agent", {}) === "agent");
check(
  "reopening the agent session activates the same panel",
  openInZone("agent", {}) === agentPanel && dock.panels.length === 2,
);
const secondAgent = openInZone("agent", { instance: "second" });
check("an agent instance keys to its own panel", panelIdFor("agent", { instance: "second" }) === "agent:second");
check(
  "a new agent instance opens a distinct panel in the right zone",
  secondAgent !== agentPanel &&
  dock.panels.length === 3 &&
  zoneOfPanel(secondAgent) === "right",
);
// --- Renaming a chat tab: in place and from the tab menu ----------------------------

const tabText = (panel) => panel.view.tab.element.querySelector(".dv-default-tab-content")?.textContent;
const renameField = (panel) => panel.view.tab.element.querySelector("input.ws-tab-rename");
const doubleClickTab = (panel) =>
  panel.view.tab.element.dispatchEvent(new window.MouseEvent("dblclick", { bubbles: true, cancelable: true }));
const pressKey = (target, key) =>
  target.dispatchEvent(new window.KeyboardEvent("keydown", { key, bubbles: true, cancelable: true }));

doubleClickTab(secondAgent);
let field = renameField(secondAgent);
check(
  "double-clicking a chat tab opens an inline field holding the tab's name",
  field !== null && field.value === "New Agent",
);
field.value = "Docs chat";
pressKey(field, "Enter");
check(
  "Enter commits the rename and the tab shows the new name",
  tabText(secondAgent) === "Docs chat" && renameField(secondAgent) === null,
);
check("a rename leaves the panel's own title alone, so nothing persists", secondAgent.title === "New Agent");
check("another chat's tab keeps its own name", tabText(agentPanel) === "New Agent");

doubleClickTab(secondAgent);
field = renameField(secondAgent);
field.value = "Changed my mind";
pressKey(field, "Escape");
check("Escape cancels the rename", tabText(secondAgent) === "Docs chat" && renameField(secondAgent) === null);

doubleClickTab(secondAgent);
field = renameField(secondAgent);
field.value = "   ";
pressKey(field, "Enter");
check("committing a blank name clears the rename", tabText(secondAgent) === "New Agent");

doubleClickTab(secondAgent);
field = renameField(secondAgent);
field.value = "By blur";
field.dispatchEvent(new window.FocusEvent("blur"));
check("leaving the field commits the rename", tabText(secondAgent) === "By blur");

doubleClickTab(treePanel);
check(
  "a tab whose panel type is not renamable has no rename field",
  renameField(treePanel) === null && tabText(treePanel) === "Workshop",
);

// The tab menu's Rename Chat asks for the name in the form modal.
await Commands.execute("workbench.action.chat.rename", { panelId: secondAgent.id });
const renameDialog = window.document.querySelector(".ws-chat-rename");
check(
  "Rename Chat opens the form modal asking 'Enter new chat name'",
  renameDialog !== null &&
  renameDialog.textContent.includes("Enter new chat name") &&
  renameDialog.classList.contains("modal-dialog--form"),
);
const renameInput = renameDialog?.querySelector("input");
check(
  "the field's placeholder is 'Chat name' and it starts on the current name",
  renameInput?.placeholder === "Chat name" && renameInput?.value === "By blur",
);
renameInput.value = "From the menu";
renameInput.dispatchEvent(new window.Event("input", { bubbles: true }));
[...renameDialog.querySelectorAll("button")].find((button) => button.textContent === "Rename").click();
check(
  "the dialog's Rename applies the name and closes the dialog",
  tabText(secondAgent) === "From the menu" && window.document.querySelector(".ws-chat-rename") === null,
);

// --- A middle click closes a chat tab; the tree's tab has nothing to close ------------

const thirdAgent = openInZone("agent", { instance: "third" });
await flush();
treePanel.view.tab.element.dispatchEvent(
  new window.MouseEvent("auxclick", { button: 1, bubbles: true, cancelable: true }),
);
await flush();
check("a middle click on the non-closable tree tab closes nothing", dock.getPanel("tree") !== undefined);
thirdAgent.view.tab.element.dispatchEvent(
  new window.MouseEvent("auxclick", { button: 1, bubbles: true, cancelable: true }),
);
await flush();
check("a middle click closes a chat tab", dock.getPanel("agent:third") === undefined);

dock.removePanel(secondAgent);
await flush();
check("closing the second agent restores the original panel count", dock.panels.length === 2);

// --- The tree requests paths, never file contents ---------------------------

check("the tree fetched the granted roots on mount", treeCalls().includes("/workspace/tree"));
check("no file contents were requested while browsing", fileCalls().length === 0);
const projectRow = rowByText("project");
check("the granted root renders as a directory row", !!projectRow);
check("the root row starts collapsed", projectRow?.getAttribute("aria-expanded") === "false");

// Expand the root: one request naming the directory path.
projectRow.click();
await flush();
const expandUrl = `/workspace/tree?path=${encodeURIComponent(ROOT)}`;
check("expanding a directory requests its path", calls.includes(expandUrl));
check("expansion marks the row expanded", projectRow.getAttribute("aria-expanded") === "true");
const childNames = [
  ...window.document.querySelectorAll(".ws-workshop-tree__children .ws-workshop-tree__name"),
].map((span) => span.textContent);
check(
  "children render folders before files in server order",
  childNames.join(",") === "src,a.txt,b.txt",
);
check("still no file contents requested after expansion", fileCalls().length === 0);

// --- Tree geometry: every row carries its depth, folders and files share one twistie box -------

{
  const depthOf = (row) => row?.style.getPropertyValue("--ws-tree-depth");
  check("the root row is at depth 1", depthOf(rowByText("project")) === "1");
  check("a child folder is at depth 2", depthOf(rowByText("src")) === "2");
  check("a child file is at depth 2", depthOf(rowByText("a.txt")) === "2");
  const fileRow = rowByText("a.txt");
  const folderRow = rowByText("src");
  check(
    "a file row opens with an empty twistie box, so its name lines up with a sibling folder's",
    fileRow?.firstElementChild?.classList.contains("ws-workshop-tree__twistie") === true &&
    fileRow.firstElementChild.querySelector("svg") === null &&
    folderRow?.firstElementChild?.classList.contains("ws-workshop-tree__twistie") === true &&
    folderRow.firstElementChild.querySelector("svg") !== null,
  );
  const children = projectRow.closest("li").querySelector(".ws-workshop-tree__children");
  check("a children list records its parent row's depth, which places its indent guide", depthOf(children) === "1");
  check("no indent guide is lit before a row holds focus", children.classList.contains("ws-workshop-tree__children--focused") === false);
  fileRow.dispatchEvent(new window.FocusEvent("focusin", { bubbles: true }));
  check(
    "a focused row lights the guide of the list holding it",
    children.classList.contains("ws-workshop-tree__children--focused"),
  );
  folderRow.dispatchEvent(new window.FocusEvent("focusin", { bubbles: true }));
  check(
    "focus moving within the list keeps its guide lit",
    children.classList.contains("ws-workshop-tree__children--focused"),
  );
  rowByText("project").dispatchEvent(new window.FocusEvent("focusin", { bubbles: true }));
  check(
    "focus on a root row lights no child guide",
    !children.classList.contains("ws-workshop-tree__children--focused"),
  );
  fileRow.dispatchEvent(new window.FocusEvent("focusin", { bubbles: true }));
  fileRow.dispatchEvent(new window.FocusEvent("focusout", { bubbles: true }));
  check(
    "leaving the tree puts the guide out",
    !children.classList.contains("ws-workshop-tree__children--focused"),
  );

  // A folder holding an expanded subfolder: only the list that holds the focused
  // row is lit, never the subfolder's own list. The stylesheet carries the lit
  // color on the focused list's own guide rather than on an inherited custom
  // property, so the class is the whole of what lights a guide (dock-css.mjs).
  const lit = (list) => list.classList.contains("ws-workshop-tree__children--focused");
  folderRow.click();
  await flush();
  const nested = folderRow.closest("li").querySelector(".ws-workshop-tree__children");
  check(
    "an expanded subfolder has a children list of its own, at its parent row's depth",
    nested !== null && nested !== children && depthOf(nested) === "2",
  );
  fileRow.dispatchEvent(new window.FocusEvent("focusin", { bubbles: true }));
  check(
    "focus on a file lights its own list and not the expanded subfolder's list",
    lit(children) && !lit(nested),
  );
  rowByText("broken").dispatchEvent(new window.FocusEvent("focusin", { bubbles: true }));
  check(
    "focus on a row inside the subfolder lights the subfolder's list and not its parent's",
    lit(nested) && !lit(children),
  );
  rowByText("broken").dispatchEvent(new window.FocusEvent("focusout", { bubbles: true }));
  folderRow.click();
  await flush();
  check("collapsing the subfolder again leaves it collapsed", folderRow.getAttribute("aria-expanded") === "false");

  // A file dragged out of the tree carries a pill with its name, which leaves the page once the drag starts.
  const sets = [];
  let image = null;
  const dragEvent = new window.Event("dragstart", { bubbles: true, cancelable: true });
  Object.defineProperty(dragEvent, "dataTransfer", {
    value: {
      setData: (type, value) => sets.push([type, value]),
      setDragImage: (element) => {
        image = { className: element.className, text: element.textContent, attached: element.isConnected };
      },
    },
  });
  fileRow.dispatchEvent(dragEvent);
  check(
    "a dragged file sets the workshop path payload",
    sets.length === 1 && sets[0][0] === "application/x-workshop-path" && sets[0][1] === `${ROOT}\\a.txt`,
  );
  check(
    "a dragged file carries a pill with its name, attached while the browser snapshots it",
    image?.className === "ws-workshop-tree__drag-pill" && image.text === "a.txt" && image.attached === true,
  );
  await new Promise((resolve) => setTimeout(resolve, 5));
  check(
    "the pill leaves the page after the drag starts",
    window.document.querySelector(".ws-workshop-tree__drag-pill") === null,
  );
}

// --- File activation opens an editor in the main zone -----------------------

rowByText("a.txt").click();
const editorA = dock.getPanel(panelIdFor("editor", { path: `${ROOT}\\a.txt` }));
check("activating a file opens an editor panel", !!editorA);
check("the editor opens in the main zone", editorA && zoneOfPanel(editorA) === "main");
check("a third zone group appears for main", dock.groups.length === 3);
await flush();
check(
  "opening a file requests its contents through the workspace API",
  fileCalls().includes(`/workspace/file?path=${encodeURIComponent(`${ROOT}\\a.txt`)}`),
);
check(
  "the editor panel mounts its CodeMirror surface",
  !!editorA && !!editorA.api && !!window.document.querySelector(".ws-editor-panel .cm-editor"),
);

// A second editor lands within the same main group (affinity, not a new zone).
const editorB = openInZone("editor", { path: `${ROOT}\\b.txt` });
check(
  "a second editor joins the existing main group",
  editorB.group.id === editorA.group.id && dock.groups.length === 3,
);
check(
  "the main group is neither the agent nor the tree group",
  editorB.group.id !== agentPanel.group.id && editorB.group.id !== treePanel.group.id,
);

// --- Overrides: a moved panel reopens in its chosen zone --------------------

const bId = panelIdFor("editor", { path: `${ROOT}\\b.txt` });
setZoneOverride(bId, "right");
dock.removePanel(editorB);
const editorB2 = openInZone("editor", { path: `${ROOT}\\b.txt` });
check("an overridden panel reopens in the override zone", zoneOfPanel(editorB2) === "right");
check(
  "the override lands the panel within the right zone's group",
  editorB2.group.id === agentPanel.group.id,
);
// Moving back to the affinity zone deletes the override.
setZoneOverride(bId, "main");
dock.removePanel(editorB2);
const editorB3 = openInZone("editor", { path: `${ROOT}\\b.txt` });
check(
  "resetting to the affinity zone deletes the override",
  zoneOfPanel(editorB3) === "main" && editorB3.group.id === editorA.group.id,
);

// --- The Workshop's active group: focusing a side zone never dims the editor tabs --------

{
  const mainGroup = editorA.group;
  const stamp = (group) => group.element.dataset.wsActiveGroup;
  check(
    "the main group is the Workshop's active group while the editors have focus",
    stamp(mainGroup) === "true" && stamp(treePanel.group) === undefined && stamp(agentPanel.group) === undefined,
  );
  treePanel.api.setActive();
  await flush();
  check("focusing the tree makes the tree's group Dockview's active group", dock.activeGroup?.id === treePanel.group.id);
  check(
    "focusing the tree leaves the main group as the Workshop's active group",
    stamp(mainGroup) === "true" && stamp(treePanel.group) === undefined,
  );
  agentPanel.api.setActive();
  await flush();
  check("focusing the agent makes the agent's group Dockview's active group", dock.activeGroup?.id === agentPanel.group.id);
  check(
    "focusing the agent leaves the main group as the Workshop's active group",
    stamp(mainGroup) === "true" && stamp(agentPanel.group) === undefined,
  );

  // A second editor group (a split) takes the stamp once it is activated, and gives it back.
  const split = dock.addPanel({
    id: "editor:split-probe",
    component: "editor",
    title: "split.txt",
    params: { path: `${ROOT}\\a.txt` },
    position: { referenceGroup: mainGroup.id, direction: "right" },
  });
  await flush();
  check("a split editor group is an editor group, stamped as the main zone", split.group.element.dataset.wsZone === "main");
  check("a split group is a different group from the first", split.group.id !== mainGroup.id);
  check(
    "activating the split takes the active-group stamp from the first group",
    stamp(split.group) === "true" && stamp(mainGroup) === undefined,
  );
  editorA.api.setActive();
  await flush();
  check(
    "activating the first group gives it back the stamp",
    stamp(mainGroup) === "true" && stamp(split.group) === undefined,
  );
  treePanel.api.setActive();
  await flush();
  check(
    "focusing the tree with two editor groups keeps the stamp on the last active editor group",
    stamp(mainGroup) === "true" && stamp(split.group) === undefined && stamp(treePanel.group) === undefined,
  );
  dock.removePanel(split);
  await flush();
  check(
    "closing the split leaves one stamped editor group",
    dock.groups.length === 3 && stamp(mainGroup) === "true",
  );
  editorA.api.setActive();
  await flush();
}

// --- An empty editor group is marked, so the stylesheet can hide its tab strip ----------

check("a group holding editors is not marked empty", editorA.group.element.dataset.wsEmpty === undefined);

// --- A zone group is rebuilt empty after its last panel closes ---------------

/** The dock's groups holding no panel. */
const emptyGroups = () => dock.groups.filter((group) => group.panels.length === 0);

const mainGroupId = editorA.group.id;
dock.removePanel(editorA);
dock.removePanel(editorB3);
await flush();
check("closing every main panel retires the old group", dock.getGroup(mainGroupId) === undefined);
check(
  "the main zone is rebuilt as an empty group instead of dying",
  dock.groups.length === 3 && emptyGroups().length === 1,
);
const emptyMain = emptyGroups()[0];
check(
  "the empty group is neither the agent nor the tree group",
  !!emptyMain && emptyMain.id !== agentPanel.group.id && emptyMain.id !== treePanel.group.id,
);
check("the rebuilt empty main group is marked empty", emptyMain?.element.dataset.wsEmpty === "true");
const editorC = openInZone("editor", { path: `${ROOT}\\c.txt` });
check("the next main-zone open keeps the group count", dock.groups.length === 3);
await flush();
check("filling the empty main group clears its empty mark", editorC.group.element.dataset.wsEmpty === undefined);
check(
  "the reopened editor fills the empty main group",
  editorC.group.id === emptyMain?.id && zoneOfPanel(editorC) === "main" && emptyGroups().length === 0,
);

// --- Tree reopen: expansion state survives for the session ------------------

const callsBeforeReopen = treeCalls().length;
dock.removePanel(treePanel);
await flush();
check(
  "closing the tree leaves the left zone as an empty group",
  dock.groups.length === 3 && emptyGroups().length === 1,
);
const emptyLeft = emptyGroups()[0];
check("the rebuilt empty left group is marked empty too", emptyLeft?.element.dataset.wsEmpty === "true");
const treePanel2 = openInZone("tree", {});
await flush();
check("the tree reopens in the left zone", zoneOfPanel(treePanel2) === "left");
check(
  "the reopened tree fills the empty left group",
  dock.groups.length === 3 && treePanel2.group.id === emptyLeft?.id && emptyGroups().length === 0,
);
check(
  "a reopened tree renders from the session cache without refetching",
  treeCalls().length === callsBeforeReopen,
);
const reopenedProjectRow = rowByText("project");
check(
  "the reopened tree keeps the root expanded",
  reopenedProjectRow?.getAttribute("aria-expanded") === "true",
);
const reopenedChildList = reopenedProjectRow?.closest("li")?.querySelector(".ws-workshop-tree__children");
check(
  "the reopened tree shows the cached children",
  !!reopenedChildList && !reopenedChildList.hidden && !!rowByText("a.txt"),
);

// --- A failed expansion surfaces a visible error row ------------------------

const srcRow = rowByText("src");
check("the nested directory renders after reopen", !!srcRow);
srcRow.click();
await flush();
const brokenRow = rowByText("broken");
check("a directory whose listing will fail renders as a row", !!brokenRow);
brokenRow.click();
await flush();
const brokenChildren = brokenRow?.closest("li")?.querySelector(".ws-workshop-tree__children");
const errorRow = brokenChildren?.querySelector(".ws-workshop-tree__error");
check("a failed expansion renders an error row", !!errorRow);
check(
  "the error row is visible rather than hidden with the collapsed list",
  !!brokenChildren && !brokenChildren.hidden,
);
check("the error row is announced as an alert", errorRow?.getAttribute("role") === "alert");
check(
  "a failed expansion leaves the row collapsed",
  brokenRow?.getAttribute("aria-expanded") === "false",
);

// --- Registry edge: unknown component names render a placeholder ------------

const unknown = createPanelComponent({ id: "x", name: "nope" });
check(
  "an unknown component name renders a labelled placeholder",
  unknown.element.textContent === "Unknown panel: nope",
);
check("isPanelType narrows registered names", isPanelType("editor") && !isPanelType("nope"));

// --- Closing the last chat tab hides the right zone ---------------------------------

check("the right zone is showing before its last chat closes", groupOfZone("right")?.api.isVisible === true);
for (const socket of agentSockets) {
  socket.readyState = 1;
  socket.onopen?.();
  socket.onmessage?.({ data: JSON.stringify({ type: "agent_session", session: "s", agent: "chat" }) });
}
await Commands.execute("workbench.action.closeActiveEditor", { panelId: "agent" });
await flush();
check("the last chat tab is gone", dock.getPanel("agent") === undefined);
check(
  "closing the chat tab releases its conversation on its socket",
  agentSockets.flatMap((socket) => socket.sent).filter((frame) => frame.type === "close").length === 1,
);
check(
  "closing the last chat tab hides the right zone, which stays alive and empty",
  groupOfZone("right") !== undefined &&
  groupOfZone("right").panels.length === 0 &&
  groupOfZone("right").api.isVisible === false,
);
check(
  "the hidden right zone shows again when a chat opens",
  openInZone("agent", { instance: "again" }).group.api.isVisible === true,
);
const chatTabs = dock.panels.length;
await Commands.execute("composer.showComposerHistory");
await flush();
await Commands.execute("composer.showComposerHistory");
await flush();
const histories = () => [...window.document.querySelectorAll(".ws-chat-history")];
check(
  "Show Chat History opens one history menu over the chats and no tab, pressed twice",
  dock.panels.length === chatTabs &&
  histories().length === 1 &&
  histories()[0].textContent === "No chat history",
);
const historyHeader = dock
  .getPanel("agent:again")
  ?.group.element.querySelector('.ws-pane-header__button[aria-label="Chat History"]');
historyHeader?.click();
await flush();
check(
  "the header's Chat History button closes the open history and keeps the focus",
  histories().length === 0 && window.document.activeElement === historyHeader,
);
const againSocket = agentSockets.at(-1);
againSocket.readyState = 1;
againSocket.onopen?.();
await Commands.execute("composer.showComposerHistory");
await flush();
check(
  "the history opens at once with the chats the tab holds, before its fresh list arrives",
  againSocket.sent.some((frame) => frame.type === "list") &&
  histories().length === 1 &&
  histories()[0].textContent === "No chat history",
);
check(
  "the history opens 12 px below its button and at least 12 px inside the window",
  histories()[0].style.top === "12px" &&
  histories()[0].style.left === "12px" &&
  histories()[0].style.right === "auto",
);
const firstShown = histories()[0];
againSocket.onmessage?.({
  data: JSON.stringify({
    type: "agents",
    agents: ["chat"],
    resumable: [{ session: "p1", agent: "chat", title: "Earlier chat" }],
  }),
});
await flush();
const pastRows = [...(histories()[0]?.querySelectorAll(".menu-item") ?? [])];
check(
  "the history asks for a fresh list and shows the chats the server sends then, in the same menu",
  againSocket.sent.some((frame) => frame.type === "list") &&
  histories()[0] === firstShown &&
  pastRows.map((row) => row.textContent).join("|") === "Earlier chatchat",
);
pastRows[0]?.dispatchEvent(new window.MouseEvent("contextmenu", { bubbles: true, clientX: 5, clientY: 5 }));
[...window.document.querySelectorAll(".menu-item")].find((item) => item.textContent === "Delete")?.click();
check(
  "Delete in a past chat's menu asks the server to discard that chat",
  againSocket.sent.some((frame) => frame.type === "discard" && frame.session === "p1"),
);
await Commands.execute("composer.showComposerHistory");
await flush();
check(
  "the history leaves out a chat whose delete this tab sent until the server's list drops it",
  histories()[0]?.textContent === "No chat history",
);
window.document.body.dispatchEvent(new window.MouseEvent("pointerdown", { bubbles: true }));
againSocket.onmessage?.({
  data: JSON.stringify({
    type: "agents",
    agents: ["chat"],
    resumable: [{ session: "p2", agent: "chat", title: "Earlier chat" }],
  }),
});
await flush();
await Commands.execute("composer.showComposerHistory");
await flush();
histories()[0]
  ?.querySelector(".menu-item")
  ?.dispatchEvent(new window.MouseEvent("contextmenu", { bubbles: true, clientX: 5, clientY: 5 }));
const rowMenuOpen = () =>
  [...window.document.querySelectorAll(".menu-popup")].some(
    (menu) => !menu.classList.contains("ws-chat-history"),
  );
const rowMenuBefore = rowMenuOpen();
againSocket.onmessage?.({
  data: JSON.stringify({
    type: "agents",
    agents: ["chat"],
    resumable: [
      { session: "p2", agent: "chat", title: "Earlier chat" },
      { session: "p9", agent: "chat", title: "Later chat" },
    ],
  }),
});
await flush();
check(
  "a fresh list that arrives while a row's menu is open leaves that menu and the rows as they are",
  rowMenuBefore &&
  rowMenuOpen() &&
  histories()[0]?.querySelectorAll(".menu-item").length === 1,
);
check(
  "a row's menu opens 4 px below the pointer",
  [...window.document.querySelectorAll(".menu-popup")].find(
    (menu) => !menu.classList.contains("ws-chat-history"),
  )?.style.top === "9px",
);
window.document.dispatchEvent(new window.KeyboardEvent("keydown", { key: "Escape" }));
await flush();
const heldRows = [...(histories()[0]?.querySelectorAll(".menu-item") ?? [])].map((row) => row.textContent);
againSocket.onmessage?.({
  data: JSON.stringify({
    type: "agents",
    agents: ["chat"],
    resumable: [
      { session: "p2", agent: "chat", title: "Earlier chat" },
      { session: "p9", agent: "chat", title: "Later chat" },
      { session: "p7", agent: "chat", title: "Newest chat" },
    ],
  }),
});
await flush();
check(
  "the open history shows the list held while a row's menu was open once that menu closes, and every later list after it",
  !rowMenuOpen() &&
  heldRows.join("|") === "Earlier chatchat|Later chatchat" &&
  [...(histories()[0]?.querySelectorAll(".menu-item") ?? [])].length === 3,
);
const rowsNow = () => [...(histories()[0]?.querySelectorAll(".menu-item") ?? [])];
rowsNow()[0]?.dispatchEvent(new window.MouseEvent("contextmenu", { bubbles: true, clientX: 5, clientY: 5 }));
againSocket.onmessage?.({
  data: JSON.stringify({
    type: "agents",
    agents: ["chat"],
    resumable: [
      { session: "p2", agent: "chat", title: "Earlier chat" },
      { session: "p9", agent: "chat", title: "Later chat" },
    ],
  }),
});
await flush();
const heldWhileOpen = rowMenuOpen() && rowsNow().length === 3;
rowsNow()[1]?.focus();
await flush();
check(
  "a focus move onto a history row that closes a row's menu keeps the focus on that row once the held list lands",
  heldWhileOpen &&
  !rowMenuOpen() &&
  rowsNow().length === 2 &&
  window.document.activeElement === rowsNow()[1],
);
rowsNow()[0]?.dispatchEvent(new window.MouseEvent("contextmenu", { bubbles: true, clientX: 5, clientY: 5 }));
againSocket.onmessage?.({
  data: JSON.stringify({
    type: "agents",
    agents: ["chat"],
    resumable: [
      { session: "p4", agent: "chat", title: "Fresh chat" },
      { session: "p2", agent: "chat", title: "Earlier chat" },
      { session: "p9", agent: "chat", title: "Later chat" },
    ],
  }),
});
await flush();
const pressed = rowsNow()[1];
pressed?.dispatchEvent(new window.MouseEvent("pointerdown", { bubbles: true }));
await flush();
const heldWhilePressed = !rowMenuOpen() && rowsNow().length === 2 && rowsNow()[1] === pressed;
pressed?.dispatchEvent(new window.MouseEvent("pointerup", { bubbles: true }));
await flush();
check(
  "a held list that lands during a press on a history row waits for the release, and then lands keeping the pressed row's element",
  heldWhilePressed && rowsNow().length === 3 && rowsNow().includes(pressed),
);
const grabbed = rowsNow()[2];
grabbed?.dispatchEvent(new window.MouseEvent("pointerdown", { bubbles: true }));
againSocket.onmessage?.({
  data: JSON.stringify({
    type: "agents",
    agents: ["chat"],
    resumable: [
      { session: "p6", agent: "chat", title: "Newer chat" },
      { session: "p4", agent: "chat", title: "Fresh chat" },
      { session: "p2", agent: "chat", title: "Earlier chat" },
      { session: "p9", agent: "chat", title: "Later chat" },
    ],
  }),
});
await flush();
const grabbedHeld = rowsNow().length === 3 && rowsNow()[2] === grabbed;
grabbed?.dispatchEvent(new window.MouseEvent("pointerup", { bubbles: true }));
await flush();
check(
  "a list that lands during a press on a history row with no row menu open waits for the release, and then lands keeping the pressed row's element",
  grabbedHeld && rowsNow().length === 4 && rowsNow().includes(grabbed),
);
window.document.body.dispatchEvent(new window.MouseEvent("pointerdown", { bubbles: true }));
await flush();
await Commands.execute("composer.showComposerHistory");
await flush();
againSocket.onmessage?.({
  data: JSON.stringify({ type: "agents", agents: ["chat"], resumable: [] }),
});
await flush();
const openBeforeHide = histories().length === 1;
await Commands.execute("workbench.action.toggleAuxiliaryBar");
await flush();
check(
  "hiding the chat pane closes the history over it",
  openBeforeHide && histories().length === 0 && groupOfZone("right").api.isVisible === false,
);
const elsewhere = window.document.body.appendChild(window.document.createElement("button"));
for (const [leave, away] of [
  ["hiding the chat pane", () => Commands.execute("workbench.action.toggleAuxiliaryBar")],
  [
    "a press outside its button",
    () =>
      window.document.body.dispatchEvent(new window.MouseEvent("pointerdown", { bubbles: true })),
  ],
  ["a focus change", () => elsewhere.focus()],
]) {
  if (groupOfZone("right").api.isVisible !== true) {
    await Commands.execute("workbench.action.toggleAuxiliaryBar");
    await flush();
  }
  await Commands.execute("composer.showComposerHistory");
  await flush();
  await away();
  await flush();
  for (const socket of agentSockets) {
    socket.onmessage?.({
      data: JSON.stringify({
        type: "agents",
        agents: ["chat"],
        resumable: [{ session: leave, agent: "chat", title: leave }],
      }),
    });
  }
  await flush();
  check(`${leave} closes the history, and its fresh list does not reopen it`, histories().length === 0);
}
const chatCount = () => dock.panels.filter((panel) => panel.api.component === "agent").length;
for (const frame of [
  { type: "agent_session", session: "p5", agent: "chat" },
  { type: "session_ended", session: "p5", message: "replay diverged" },
  {
    type: "agents",
    agents: ["chat"],
    resumable: [{ session: "p5", agent: "chat", title: "Diverged chat" }],
  },
]) {
  againSocket.onmessage?.({ data: JSON.stringify(frame) });
}
await flush();
const chatsBeforePick = chatCount();
await Commands.execute("composer.showComposerHistory");
await flush();
check(
  "the history marks the row of the chat a released tab still shows",
  [...(histories()[0]?.querySelectorAll(".menu-item") ?? [])].some(
    (row) => row.classList.contains("menu-item--current") && row.textContent?.startsWith("Diverged chat"),
  ),
);
[...(histories()[0]?.querySelectorAll(".menu-item") ?? [])]
  .find((row) => row.textContent?.startsWith("Diverged chat"))
  ?.click();
await flush();
check(
  "picking a chat whose tab was released resumes it in that tab, so its draft stays",
  dock.getPanel("agent:again") !== undefined &&
  chatCount() === chatsBeforePick &&
  againSocket.sent.at(-1)?.type === "resume" &&
  againSocket.sent.at(-1)?.session === "p5",
);
againSocket.onmessage?.({
  data: JSON.stringify({ type: "agent_session", session: "p5", agent: "chat" }),
});
await flush();
await new Promise((resolve) => window.requestAnimationFrame(resolve));
await flush();
await Commands.execute("composer.showComposerHistory");
await flush();
check(
  "the history marks the row of the chat its tab holds",
  [...(histories()[0]?.querySelectorAll(".menu-item") ?? [])].some(
    (row) => row.classList.contains("menu-item--current") && row.textContent?.startsWith("Diverged chat"),
  ),
);
window.document.dispatchEvent(new window.KeyboardEvent("keydown", { key: "Escape" }));
await flush();
elsewhere.focus();
await Commands.execute("composer.showComposerHistory");
await flush();
const movedIn = histories()[0]?.contains(window.document.activeElement) === true;
window.document.dispatchEvent(new window.KeyboardEvent("keydown", { key: "Escape" }));
await flush();
check(
  "Escape in a history the command opened returns the focus to where it was",
  movedIn && histories().length === 0 && window.document.activeElement === elsewhere,
);
await Commands.execute("composer.showComposerHistory");
await flush();
elsewhere.disabled = true;
window.document.dispatchEvent(new window.KeyboardEvent("keydown", { key: "Escape" }));
await flush();
check(
  "Escape gives the focus to the Chat History button when the element the command left can no longer take it",
  histories().length === 0 &&
  window.document.activeElement ===
  window.document.querySelector(
    '[data-ws-zone="right"] .ws-pane-header__button[aria-label="Chat History"]',
  ),
);
elsewhere.disabled = false;

{
  const button = window.document.querySelector(
    '[data-ws-zone="right"] .ws-pane-header__button[aria-label="Chat History"]',
  );
  button.click();
  await flush();
  const row = histories()[0]?.querySelector(".menu-item");
  row?.dispatchEvent(
    new window.MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: 10, clientY: 10 }),
  );
  await flush();
  const openBefore = window.document.querySelectorAll(".menu-popup").length;
  button.click();
  await flush();
  const openAfter = window.document.querySelectorAll(".menu-popup").length;
  check(
    "toggling the Chat History button closes an open row context menu too",
    openBefore === 2 && openAfter === 0,
  );
}

{
  const first = openInZone("agent", { instance: "dup-a", session: "dup-session" });
  await flush();
  const firstSocket = agentSockets.at(-1);
  const second = openInZone("agent", { instance: "dup-b", session: "dup-session" });
  await flush();
  const secondSocket = agentSockets.at(-1);
  firstSocket.readyState = 1;
  firstSocket.onopen?.();
  secondSocket.readyState = 1;
  secondSocket.onopen?.();
  const frame = JSON.stringify({
    type: "agents",
    agents: ["chat"],
    resumable: [{ session: "dup-session", agent: "chat", title: "Duplicate chat" }],
  });
  firstSocket.onmessage?.({ data: frame });
  secondSocket.onmessage?.({ data: frame });
  await flush();
  check(
    "two restored tabs for the same session close only the duplicate, reveal the survivor, and resume it once",
    dock.getPanel(first.id) === undefined &&
    dock.getPanel(second.id) !== undefined &&
    dock.activePanel === second &&
    firstSocket.sent.every((sent) => sent.type !== "resume") &&
    secondSocket.sent.some((sent) => sent.type === "resume" && sent.session === "dup-session"),
  );
  second.api.close();
  await flush();
}

{
  const button = window.document.querySelector(
    '[data-ws-zone="right"] .ws-pane-header__button[aria-label="Chat History"]',
  );
  button.click();
  button.click();
  await flush();
  check(
    "clicking the Chat History button twice before the panel chunk settles leaves history closed",
    histories().length === 0,
  );
}

{
  const other = openInZone("agent", { instance: "other-tab", session: "other-session" });
  await flush();
  const otherSocket = agentSockets.at(-1);
  otherSocket.readyState = 1;
  otherSocket.onopen?.();
  const listFrame = JSON.stringify({
    type: "agents",
    agents: ["chat"],
    resumable: [{ session: "other-session", agent: "chat", title: "Other tab chat" }],
  });
  otherSocket.onmessage?.({ data: listFrame });
  otherSocket.onmessage?.({
    data: JSON.stringify({ type: "agent_session", session: "other-session", agent: "chat" }),
  });
  againSocket.onmessage?.({ data: listFrame });
  await flush();
  dock.getPanel("agent:again")?.api.setActive();
  await flush();

  const button = window.document.querySelector(
    '[data-ws-zone="right"] .ws-pane-header__button[aria-label="Chat History"]',
  );
  button.click();
  await flush();
  histories()[0]
    ?.querySelector(".menu-item")
    ?.dispatchEvent(new window.MouseEvent("contextmenu", { bubbles: true, clientX: 5, clientY: 5 }));
  [...window.document.querySelectorAll(".menu-item")].find((item) => item.textContent === "Delete")?.click();
  await flush();
  button.click();
  await flush();
  check(
    "deleting another open tab's chat from history hides it immediately even when reopened before the server updates the list",
    otherSocket.sent.some((frame) => frame.type === "discard" && frame.session === "other-session") &&
    histories()[0]?.textContent === "No chat history",
  );
  otherSocket.onmessage?.({
    data: JSON.stringify({
      type: "discard_refused",
      session: "other-session",
      message: "still running",
      released: false,
    }),
  });
  await flush();
  check(
    "a discard_refused on another tab restores that chat inside an already-open history menu",
    histories()[0]?.textContent?.includes("Other tab chat") === true,
  );
  button.click();
  other.api.close();
  await flush();
}

{
  const primary = groupOfZone("right");
  const split = dock.addPanel({
    id: "agent:split-group",
    component: "agent",
    title: "Split chat",
    params: { instance: "split-group", session: "split-session" },
    position: { referenceGroup: primary, direction: "below" },
  });
  await flush();
  const splitSocket = agentSockets.at(-1);
  splitSocket.readyState = 1;
  splitSocket.onopen?.();
  const listFrame = JSON.stringify({
    type: "agents",
    agents: ["chat"],
    resumable: [
      { session: "again-session", agent: "chat", title: "Primary chat" },
      { session: "split-session", agent: "chat", title: "Split chat" },
    ],
  });
  againSocket.onmessage?.({ data: listFrame });
  splitSocket.onmessage?.({ data: listFrame });
  splitSocket.onmessage?.({
    data: JSON.stringify({ type: "agent_session", session: "split-session", agent: "chat" }),
  });
  await flush();
  dock.getPanel("agent:again")?.api.setActive();
  await flush();

  const splitButton = split.group.element.querySelector(
    '.ws-pane-header__button[aria-label="Chat History"]',
  );
  splitButton.click();
  await flush();
  const currentTitle = histories()[0]
    ?.querySelector(".menu-item--current")
    ?.getAttribute("title");
  check(
    "the Chat History button in a split group marks its own group's active chat as current",
    currentTitle === "Split chat",
  );
  splitButton.click();
  split.api.setActive();
  window.document.body.focus();
  await Commands.execute("composer.showComposerHistory");
  await flush();
  window.document.dispatchEvent(new window.KeyboardEvent("keydown", { key: "Escape" }));
  await flush();
  check(
    "Show Chat History anchors to the active split right-zone group's own Chat History button",
    histories().length === 0 && window.document.activeElement === splitButton,
  );
  split.api.close();
  await flush();
}

{
  const binding = dock.addPanel({
    id: "agent:binding-history",
    component: "agent",
    title: "Binding chat",
    params: { instance: "binding-history" },
    position: { referenceGroup: groupOfZone("right") },
  });
  await flush();
  const bindingSocket = agentSockets.at(-1);
  bindingSocket.readyState = 1;
  bindingSocket.onopen?.();
  bindingSocket.onmessage?.({
    data: JSON.stringify({
      type: "agents",
      agents: ["chat"],
      resumable: [
        { session: "again-session", agent: "chat", title: "Primary chat" },
        { session: "bound-session", agent: "chat", title: "Bound chat" },
      ],
    }),
  });
  await flush();
  const historyBtn = groupOfZone("right").element.querySelector(
    '.ws-pane-header__button[aria-label="Chat History"]',
  );
  historyBtn.click();
  await flush();
  const beforeBind = histories()[0]?.querySelector(".menu-item--current");
  bindingSocket.onmessage?.({
    data: JSON.stringify({ type: "agent_session", session: "bound-session", agent: "chat" }),
  });
  await flush();
  const afterBind = histories()[0]
    ?.querySelector(".menu-item--current")
    ?.getAttribute("title");
  check(
    "binding a tab's session while the history menu is open updates its current row even when the chat list is unchanged",
    beforeBind === null && afterBind === "Bound chat",
  );
  historyBtn.click();
  binding.api.close();
  await flush();
}

{
  await Commands.execute("workbench.action.toggleAuxiliaryBar");
  await flush();
  const hidden = groupOfZone("right")?.api.isVisible === false;
  await Commands.execute("composer.showComposerHistory");
  await flush();
  check(
    "Show Chat History reveals a hidden right pane and opens the history menu",
    hidden && groupOfZone("right")?.api.isVisible === true && histories().length === 1,
  );
  window.document.dispatchEvent(new window.KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
  await flush();
}

{
  const moved = dock.addPanel({
    id: "agent:main-zone-history",
    component: "agent",
    title: "Main chat",
    params: { instance: "main-zone-history" },
    position: { referenceGroup: groupOfZone("main") },
  });
  await flush();
  moved.api.setActive();
  await Commands.execute("composer.showComposerHistory");
  await flush();
  const openWithVisibleRight = histories().length === 1;
  await Commands.execute("workbench.action.toggleAuxiliaryBar");
  await flush();
  const hidden = groupOfZone("right")?.api.isVisible === false;
  check(
    "Show Chat History anchors to an active chat outside the right pane even when the right pane is visible",
    openWithVisibleRight && hidden && histories().length === 1,
  );
  window.document.dispatchEvent(new window.KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
  await flush();
  await Commands.execute("composer.showComposerHistory");
  await flush();
  check(
    "Show Chat History keeps a hidden right pane closed when the active chat lives in another zone",
    hidden && groupOfZone("right")?.api.isVisible === false && histories().length === 1,
  );
  window.document.dispatchEvent(new window.KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
  await flush();
  moved.api.close();
  await Commands.execute("workbench.action.toggleAuxiliaryBar");
  await flush();
}

{
  await Commands.execute("composer.showComposerHistory");
  await flush();
  const openBeforeLayout = histories().length === 1;
  dock.fromJSON(dock.toJSON());
  await flush();
  check(
    "loading a workspace layout closes an open chat history",
    openBeforeLayout && histories().length === 0,
  );
}

if (failures.length > 0) {
  console.error(`workshop-zones: ${failures.length} failure(s)`);
  for (const failure of failures) console.error(`  - ${failure}`);
  process.exit(1);
}
console.log("workshop-zones: all assertions passed");
process.exit(0);
