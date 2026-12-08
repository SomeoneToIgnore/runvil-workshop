// Unit test for the shared action menu (dropdown.ts), the floating menu
// the workshop's mode chip and model picker open. Bundles the module with
// esbuild and drives it against jsdom. Covers: opening renders a
// role=menu of menuitem buttons and wires the trigger's
// aria-haspopup/expanded/controls; activating an item runs its action,
// closes the menu, and restores the trigger's prior aria attributes; a
// danger item has the modifier class and an iconHtml renders inside
// the item; Escape closes and returns focus to the trigger; an outside
// pointer press closes while an inside press does not; showing an
// anchored menu from the same trigger toggles it closed, showing a point
// menu from it opens it anew at the new point, and showing from another
// trigger swaps menus; an update replaces the rows in place and keeps the
// element of each unchanged row by its key, and an update that reorders
// the rows around the focused row keeps the menu open and the focus on
// that row; a menu opened from inside another closes alone;
// ArrowDown/ArrowUp/Home/End move focus through the items with wrapping;
// a menu that would overflow the right edge lines up with the trigger's
// right edge or keeps its inset; dispose() closes an open menu so a
// disposed owner leaves no orphan in the DOM.
// Run: node test/workshop-dropdown.mjs (from crates/workshop/look).
import path from "node:path";
import { fileURLToPath } from "node:url";
import * as esbuild from "esbuild";
import { JSDOM } from "jsdom";

const lookDir = path.join(path.dirname(fileURLToPath(import.meta.url)), "..");

const dom = new JSDOM("", { url: "http://127.0.0.1:7910/" });
const { window } = dom;
globalThis.window = window;
globalThis.document = window.document;
globalThis.HTMLElement = window.HTMLElement;
globalThis.HTMLButtonElement = window.HTMLButtonElement;
globalThis.Element = window.Element;
globalThis.Node = window.Node;
globalThis.MutationObserver = window.MutationObserver;

const bundle = await esbuild.build({
  entryPoints: [path.join(lookDir, "dropdown.ts")],
  bundle: true,
  write: false,
  format: "esm",
  platform: "browser",
  target: "es2022",
  logLevel: "silent",
  // The module imports its colocated CSS; the test drives only the JS,
  // and jsdom applies no stylesheets anyway.
  loader: { ".css": "empty" },
});
const { DropdownMenu } = await import(
  `data:text/javascript;base64,${Buffer.from(bundle.outputFiles[0].text).toString("base64")}`
);

const failures = [];
function check(name, condition) {
  if (!condition) failures.push(name);
}

function menuEl() {
  return window.document.querySelector(".menu-popup");
}

function itemsOf(menu) {
  return [...menu.querySelectorAll(".menu-item")];
}

function pressKey(target, key) {
  target.dispatchEvent(new window.KeyboardEvent("keydown", { key, bubbles: true, cancelable: true }));
}

function pointerDownOn(target) {
  target.dispatchEvent(new window.Event("pointerdown", { bubbles: true }));
}

function blurringMoves(run) {
  const insertBefore = window.Node.prototype.insertBefore;
  const remove = window.Element.prototype.remove;
  const blurWithin = (node) => {
    if (node.contains(window.document.activeElement)) {
      window.document.activeElement.blur();
    }
  };
  window.Node.prototype.insertBefore = function (node, child) {
    blurWithin(node);
    return insertBefore.call(this, node, child);
  };
  window.Element.prototype.remove = function () {
    blurWithin(this);
    return remove.call(this);
  };
  try {
    run();
  } finally {
    window.Node.prototype.insertBefore = insertBefore;
    window.Element.prototype.remove = remove;
  }
}

const trigger = window.document.createElement("button");
trigger.type = "button";
trigger.textContent = "open";
window.document.body.appendChild(trigger);
const otherTrigger = window.document.createElement("button");
otherTrigger.type = "button";
window.document.body.appendChild(otherTrigger);

const dropdown = new DropdownMenu();

// --- Opening renders the menu and wires the trigger's aria state ------------

let firstClicks = 0;
let dangerClicks = 0;
dropdown.show(trigger, [
  { label: "First", iconHtml: "<svg></svg>", onClick: () => (firstClicks += 1) },
  { label: "Second", danger: true, onClick: () => (dangerClicks += 1) },
]);

{
  const menu = menuEl();
  check("showing appends one menu to the document", menu !== null);
  check("the menu has role=menu", menu?.getAttribute("role") === "menu");
  const items = itemsOf(menu);
  check("the menu renders one button per item", items.length === 2);
  check(
    "every item is a type=button menuitem",
    items.every(
      (item) =>
        item instanceof window.HTMLButtonElement &&
        item.type === "button" &&
        item.getAttribute("role") === "menuitem",
    ),
  );
  check("an item renders its label", items[0]?.textContent === "First");
  check(
    "an iconHtml renders inside the item's icon span",
    items[0]?.querySelector(".menu-item__icon svg") !== null,
  );
  check(
    "a danger item has the danger modifier class",
    items[1]?.classList.contains("menu-item--danger") === true &&
    items[0]?.classList.contains("menu-item--danger") === false,
  );
  check("the trigger gains aria-haspopup=menu", trigger.getAttribute("aria-haspopup") === "menu");
  check("the trigger gains aria-expanded=true", trigger.getAttribute("aria-expanded") === "true");
  check("the trigger's aria-controls names the menu", trigger.getAttribute("aria-controls") === menu?.id);
}

// --- Arrow keys, Home, and End move focus through the items -----------------

{
  const menu = menuEl();
  const items = itemsOf(menu);
  pressKey(menu, "ArrowDown");
  check("ArrowDown from the menu focuses the first item", window.document.activeElement === items[0]);
  pressKey(menu, "ArrowDown");
  check("ArrowDown advances to the next item", window.document.activeElement === items[1]);
  pressKey(menu, "ArrowDown");
  check("ArrowDown wraps from the last item to the first", window.document.activeElement === items[0]);
  pressKey(menu, "ArrowUp");
  check("ArrowUp wraps from the first item to the last", window.document.activeElement === items[1]);
  pressKey(menu, "Home");
  check("Home jumps to the first item", window.document.activeElement === items[0]);
  pressKey(menu, "End");
  check("End jumps to the last item", window.document.activeElement === items[1]);
}

// --- Activating an item runs its action and closes the menu -----------------

{
  itemsOf(menuEl())[0].click();
  check("clicking an item runs its onClick once", firstClicks === 1 && dangerClicks === 0);
  check("clicking an item closes the menu", menuEl() === null);
  check("closing removes aria-haspopup from the trigger", trigger.getAttribute("aria-haspopup") === null);
  check("closing removes aria-expanded from the trigger", trigger.getAttribute("aria-expanded") === null);
  check("closing removes aria-controls from the trigger", trigger.getAttribute("aria-controls") === null);
}

// --- Escape closes and returns focus to the trigger --------------------------

{
  dropdown.show(trigger, [{ label: "Only", onClick: () => undefined }]);
  check("the menu reopens for the Escape case", menuEl() !== null);
  pressKey(window.document, "Escape");
  check("Escape closes the menu", menuEl() === null);
  check("Escape returns focus to the trigger", window.document.activeElement === trigger);
}

// --- Outside pointer presses close; inside presses do not --------------------

{
  dropdown.show(trigger, [{ label: "Only", onClick: () => undefined }]);
  pointerDownOn(itemsOf(menuEl())[0]);
  check("a pointer press inside the menu keeps it open", menuEl() !== null);
  pointerDownOn(trigger);
  check("a pointer press on the trigger keeps the menu open", menuEl() !== null);
  pointerDownOn(window.document.body);
  check("a pointer press outside the menu closes it", menuEl() === null);
}

// --- Same-trigger show toggles closed; another trigger swaps menus -----------

{
  dropdown.show(trigger, [{ label: "Only", onClick: () => undefined }]);
  const first = menuEl();
  dropdown.show(trigger, [{ label: "Only", onClick: () => undefined }]);
  check("showing again from the same trigger toggles the menu closed", menuEl() === null);
  check("the toggled-away menu left the document", first?.isConnected === false);

  dropdown.show(trigger, [{ label: "Only", onClick: () => undefined }]);
  const before = menuEl();
  dropdown.show(otherTrigger, [{ label: "Other", onClick: () => undefined }]);
  const after = menuEl();
  check(
    "showing from another trigger swaps to a new menu",
    before?.isConnected === false && after !== null && after !== before,
  );
  check(
    "the swap moves the aria wiring to the new trigger",
    trigger.getAttribute("aria-expanded") === null && otherTrigger.getAttribute("aria-expanded") === "true",
  );
  check(
    "one menu at a time",
    window.document.querySelectorAll(".menu-popup").length === 1,
  );

  const three = (prefix) =>
    ["a", "b", "c"].map((name) => ({ label: `${prefix}${name}`, onClick: () => undefined }));
  dropdown.show(trigger, three("old-"));
  const shown = menuEl();
  itemsOf(shown)[1]?.focus();
  shown.scrollTop = 7;
  blurringMoves(() => dropdown.update(three("new-")));
  check(
    "updating an open menu, in an engine that blurs a node it removes, replaces its rows in place, keeping the focused row and the scroll",
    menuEl() === shown &&
    itemsOf(shown).map((item) => item.textContent).join("|") === "new-a|new-b|new-c" &&
    window.document.activeElement === itemsOf(shown)[1] &&
    shown.scrollTop === 7,
  );
  dropdown.close();

  const keyed = (names) =>
    names.map((name) => ({ label: name, key: name, onClick: () => undefined }));
  dropdown.show(trigger, keyed(["a", "b", "c"]));
  const focusedRow = itemsOf(menuEl())[1];
  focusedRow?.focus();
  const scrolled = [];
  window.HTMLElement.prototype.scrollIntoView = function (options) {
    scrolled.push([this.textContent, options?.block]);
  };
  dropdown.update(keyed(["new", "a", "b", "c"]));
  delete window.HTMLElement.prototype.scrollIntoView;
  check(
    "an update keeps the element and the focus of the unchanged row with the same key when rows are inserted above it, and brings that row into view",
    window.document.activeElement === focusedRow &&
    focusedRow?.textContent === "b" &&
    itemsOf(menuEl()).map((item) => item.textContent).join("|") === "new|a|b|c" &&
    JSON.stringify(scrolled) === JSON.stringify([["b", "nearest"]]),
  );
  dropdown.close();

  const clicked = [];
  const tagged = (names, tag) =>
    names.map((name) => ({ label: name, key: name, onClick: () => clicked.push(`${tag}:${name}`) }));
  dropdown.show(trigger, tagged(["a", "b", "c"], "old"));
  const moved = itemsOf(menuEl())[2];
  moved?.focus();
  let blurs = 0;
  moved?.addEventListener("blur", () => blurs++);
  blurringMoves(() => dropdown.update(tagged(["c", "a", "b"], "new")));
  const keptMoved = dropdown.isOpen && itemsOf(menuEl())[0] === moved && window.document.activeElement === moved;
  moved?.click();
  check(
    "an update that reorders the rows around the focused unchanged row, in an engine that blurs a node it moves, keeps the menu open, the row's element, and the focus with no blur, and its click runs the new item's action",
    keptMoved && blurs === 0 && JSON.stringify(clicked) === JSON.stringify(["new:c"]),
  );

  dropdown.show(trigger, keyed(["a", "b", "c", "d"]));
  const order = () => itemsOf(menuEl()).map((item) => item.textContent).join("");
  itemsOf(menuEl())[1]?.dispatchEvent(new window.PointerEvent("pointerdown", { bubbles: true, button: 0 }));
  dropdown.update(keyed(["x", "c", "b", "a", "d"]));
  dropdown.update(keyed(["c", "b", "a", "d"]));
  const heldWhilePressed = order();
  window.document.dispatchEvent(new window.PointerEvent("pointerup", { bubbles: true, button: 0 }));
  const heldAtRelease = order();
  const tick = () => new Promise((resolve) => setTimeout(resolve, 0));
  await tick();
  check(
    "a list that lands during a press on a row waits until a task after the release, so the release's click lands on the pressed row, and then the newest list lands",
    heldWhilePressed === "abcd" && heldAtRelease === "abcd" && order() === "cbad",
  );
  dropdown.close();

  const pointer = (type, init) => new window.PointerEvent(type, { bubbles: true, ...init });
  const ended = [];
  dropdown.show(trigger, keyed(["a", "b", "c", "d"]));
  itemsOf(menuEl())[1]?.dispatchEvent(pointer("pointerdown", { pointerType: "touch", button: 0 }));
  dropdown.update(keyed(["d", "c", "b", "a"]));
  window.document.dispatchEvent(pointer("pointerup", { pointerType: "touch", button: 0 }));
  await tick();
  ended.push(order());
  menuEl()?.dispatchEvent(new window.MouseEvent("click", { bubbles: true }));
  await tick();
  ended.push(order());
  itemsOf(menuEl())[1]?.dispatchEvent(pointer("pointerdown", { pointerType: "mouse", button: 2 }));
  dropdown.update(keyed(["a", "b", "c", "d"]));
  window.document.dispatchEvent(pointer("pointerup", { pointerType: "mouse", button: 2 }));
  await tick();
  ended.push(order());
  menuEl()?.dispatchEvent(new window.MouseEvent("contextmenu", { bubbles: true, button: 2 }));
  await tick();
  ended.push(order());
  itemsOf(menuEl())[1]?.dispatchEvent(pointer("pointerdown", { pointerType: "mouse", button: 0, ctrlKey: true }));
  dropdown.update(keyed(["d", "c", "b", "a"]));
  window.document.dispatchEvent(pointer("pointerup", { pointerType: "mouse", button: 0, ctrlKey: true }));
  await tick();
  const afterCtrlPointerUp = order();
  menuEl()?.dispatchEvent(new window.MouseEvent("contextmenu", { bubbles: true, button: 0, ctrlKey: true }));
  await tick();
  const afterCtrlContextMenu = order();
  check(
    "a Ctrl+left-click holds updates past pointerup until contextmenu lands",
    afterCtrlPointerUp === "abcd" && afterCtrlContextMenu === "dcba",
  );
  dropdown.update(keyed(["a", "b", "c", "d"]));
  itemsOf(menuEl())[1]?.focus();
  itemsOf(menuEl())[1]?.dispatchEvent(new window.KeyboardEvent("keydown", { bubbles: true, key: " " }));
  dropdown.update(keyed(["d", "c", "b", "a"]));
  await tick();
  ended.push(order());
  window.document.dispatchEvent(new window.KeyboardEvent("keyup", { bubbles: true, key: " " }));
  await tick();
  ended.push(order());
  itemsOf(menuEl())[1]?.dispatchEvent(pointer("pointerdown", { pointerType: "mouse", button: 1 }));
  dropdown.update(keyed(["a", "b", "c", "d"]));
  window.document.dispatchEvent(pointer("pointerup", { pointerType: "mouse", button: 1 }));
  await tick();
  ended.push(order());
  menuEl()?.dispatchEvent(new window.MouseEvent("auxclick", { bubbles: true, button: 1 }));
  await tick();
  ended.push(order());
  itemsOf(menuEl())[1]?.focus();
  itemsOf(menuEl())[1]?.dispatchEvent(new window.KeyboardEvent("keydown", { bubbles: true, key: " ", metaKey: true }));
  dropdown.update(keyed(["d", "c", "b", "a"]));
  await tick();
  ended.push(order());
  itemsOf(menuEl())[1]?.focus();
  itemsOf(menuEl())[1]?.dispatchEvent(new window.KeyboardEvent("keydown", { bubbles: true, key: " ", code: "Space" }));
  dropdown.update(keyed(["a", "b", "c", "d"]));
  await tick();
  ended.push(order());
  window.document.dispatchEvent(new window.KeyboardEvent("keyup", { bubbles: true, key: "\u00a0", code: "Space" }));
  await tick();
  ended.push(order());
  check(
    "a list that lands during a touch, a secondary or middle press, or a Space press waits until the click, the context menu, the auxclick, or the keyup that ends it, and Cmd+Space starts no press",
    JSON.stringify(ended) ===
    JSON.stringify(["abcd", "dcba", "dcba", "abcd", "abcd", "dcba", "dcba", "abcd", "dcba", "dcba", "abcd"]),
  );
  dropdown.close();

  const unreleased = [];
  dropdown.show(trigger, keyed(["a", "b", "c", "d"]));
  itemsOf(menuEl())[1]?.dispatchEvent(pointer("pointerdown", { button: 0 }));
  dropdown.update(keyed(["d", "c", "b", "a"]));
  window.document.dispatchEvent(pointer("pointermove", { buttons: 1 }));
  await tick();
  unreleased.push(order());
  window.document.dispatchEvent(pointer("pointermove", { buttons: 0 }));
  await tick();
  unreleased.push(order());
  itemsOf(menuEl())[1]?.dispatchEvent(pointer("pointerdown", { button: 0 }));
  dropdown.update(keyed(["a", "b", "c", "d"]));
  window.dispatchEvent(new window.Event("blur"));
  await tick();
  unreleased.push(order());
  itemsOf(menuEl())[1]?.dispatchEvent(pointer("pointerdown", { pointerType: "touch", button: 0 }));
  dropdown.update(keyed(["d", "c", "b", "a"]));
  window.document.dispatchEvent(pointer("pointerup", { pointerType: "touch", button: 0 }));
  await new Promise((resolve) => setTimeout(resolve, 600));
  unreleased.push(order());
  itemsOf(menuEl())[1]?.dispatchEvent(pointer("pointerdown", { pointerType: "touch", button: 0 }));
  dropdown.update(keyed(["a", "b", "c", "d"]));
  window.document.dispatchEvent(pointer("pointercancel", { pointerType: "touch" }));
  await tick();
  unreleased.push(order());
  itemsOf(menuEl())[1]?.dispatchEvent(pointer("pointerdown", { pointerType: "touch", button: 0 }));
  window.document.dispatchEvent(pointer("pointerup", { pointerType: "touch", button: 0 }));
  itemsOf(menuEl())[1]?.dispatchEvent(pointer("pointerdown", { button: 0 }));
  dropdown.update(keyed(["d", "c", "b", "a"]));
  await new Promise((resolve) => setTimeout(resolve, 600));
  unreleased.push(order());
  window.document.dispatchEvent(pointer("pointerup", { button: 0 }));
  await tick();
  unreleased.push(order());
  check(
    "a press whose release never comes ends when the pointer moves with no button down or the window loses the focus, a tap that no click follows ends half a second after its release, a cancel ends a press, and a new press stops the timer of the tap before it",
    JSON.stringify(unreleased) === JSON.stringify(["abcd", "dcba", "abcd", "dcba", "abcd", "abcd", "dcba"]),
  );
  dropdown.close();

  const inner = new DropdownMenu();
  const nested = (names) =>
    names.map((name) => ({
      label: name,
      key: name,
      onClick: () => undefined,
      onContextMenu: (row, point) => inner.show(row, [{ label: "Delete", onClick: () => undefined }], point),
    }));
  dropdown.show(trigger, nested(["a", "b", "c"]));
  const opener = itemsOf(menuEl())[1];
  opener?.dispatchEvent(pointer("pointerdown", { pointerType: "mouse", button: 2 }));
  dropdown.update(nested(["c", "b", "a"]));
  opener?.dispatchEvent(new window.MouseEvent("contextmenu", { bubbles: true, cancelable: true, button: 2, clientX: 1, clientY: 1 }));
  await tick();
  const openedNested = order() === "abc" && opener?.isConnected === true && inner.isOpen;
  dropdown.update(nested(["b", "c", "a"]));
  await tick();
  const whileNested = openedNested && order() === "abc" && opener?.isConnected === true;
  inner.close();
  await tick();
  await tick();
  check(
    "a list that lands as a row's own menu opens, or while it is open, waits until that menu closes, however the focus moves, so the row the menu hangs on stays, and then the newest list lands",
    whileNested && order() === "bca" && itemsOf(menuEl())[0] === opener,
  );
  inner.show(opener, [{ label: "Delete", onClick: () => undefined }], { x: 1, y: 1 });
  trigger.dispatchEvent(pointer("pointerdown", { pointerType: "mouse", button: 2 }));
  check(
    "a press on the trigger of the menu a row's menu hangs on closes only the row's menu and gives its focus back to the row",
    !inner.isOpen && dropdown.isOpen && window.document.activeElement === opener,
  );
  inner.close();
  dropdown.close();
  dropdown.show(trigger, keyed(["a", "b"]));
  itemsOf(menuEl())[0]?.focus();
  const pressedAway = window.document.body.appendChild(window.document.createElement("div"));
  pressedAway.dispatchEvent(pointer("pointerdown", { pointerType: "mouse", button: 0 }));
  check(
    "an outside press that closes a menu whose trigger sits in no menu leaves the focus off that trigger",
    !dropdown.isOpen && window.document.activeElement !== trigger,
  );
  pressedAway.remove();
  dropdown.show(trigger, nested(["a", "b", "c"]));
  inner.show(itemsOf(menuEl())[1], [{ label: "Delete", onClick: () => undefined }], { x: 1, y: 1 });
  const away = window.document.body.appendChild(window.document.createElement("button"));
  away.focus();
  check(
    "a focus move from a row's menu to outside both menus closes both",
    !inner.isOpen && !dropdown.isOpen,
  );
  away.remove();
  inner.dispose();
  dropdown.close();

  const acted = [];
  dropdown.show(trigger, [
    { label: "Row", key: "row", onClick: () => acted.push("click"), onContextMenu: () => acted.push("menu") },
  ]);
  const ctrlRow = itemsOf(menuEl())[0];
  ctrlRow?.dispatchEvent(pointer("pointerdown", { button: 0, ctrlKey: true }));
  ctrlRow?.dispatchEvent(new window.MouseEvent("contextmenu", { bubbles: true, cancelable: true, button: 0, ctrlKey: true }));
  ctrlRow?.dispatchEvent(new window.MouseEvent("click", { bubbles: true, button: 0, ctrlKey: true, detail: 1 }));
  const afterCtrl = JSON.stringify(acted);
  ctrlRow?.dispatchEvent(pointer("pointerdown", { button: 0 }));
  ctrlRow?.dispatchEvent(new window.MouseEvent("click", { bubbles: true, button: 0, detail: 1 }));
  dropdown.show(trigger, [
    { label: "Row", key: "row", onClick: () => acted.push("click"), onContextMenu: () => acted.push("menu") },
  ]);
  const chromiumRow = itemsOf(menuEl())[0];
  chromiumRow?.dispatchEvent(pointer("pointerdown", { button: 0, ctrlKey: true }));
  chromiumRow?.dispatchEvent(new window.MouseEvent("contextmenu", { bubbles: true, cancelable: true, button: 0, ctrlKey: true }));
  chromiumRow?.dispatchEvent(new window.MouseEvent("click", { bubbles: true, ctrlKey: true, detail: 0 }));
  check(
    "a Ctrl+click that opens a row's menu and then clicks, as WebKit's does on macOS, runs only the menu, while the next click, or a keyboard click after a Chromium Ctrl+click that sends no click, runs the row",
    afterCtrl === JSON.stringify(["menu"]) &&
    JSON.stringify(acted) === JSON.stringify(["menu", "click", "menu", "click"]),
  );
  dropdown.close();

  dropdown.show(trigger, [{ label: "Only", onClick: () => undefined }], { x: 10, y: 10 });
  const pointed = menuEl();
  dropdown.show(trigger, [{ label: "Only", onClick: () => undefined }], { x: 30, y: 40 });
  check(
    "showing a point menu again from the same trigger opens it anew at the new point",
    pointed?.isConnected === false &&
    menuEl()?.style.left === "30px" &&
    menuEl()?.style.top === "40px",
  );
  const atPoint = menuEl();
  window.dispatchEvent(new window.Event("resize"));
  check(
    "a menu opened at a point closes when the window resizes and gives the focus it held back to its trigger",
    atPoint?.isConnected === false &&
    dropdown.isOpen === false &&
    window.document.activeElement === trigger,
  );
  dropdown.close();
}

// --- The composer skin: check-only selection, descriptions, placement --------

{
  const anchored = window.document.createElement("button");
  anchored.type = "button";
  window.document.body.appendChild(anchored);
  // jsdom has no layout, so the trigger's rect and the menu's measured size are stubbed.
  anchored.getBoundingClientRect = () => ({
    x: 40, y: 200, left: 40, right: 100, top: 200, bottom: 224, width: 60, height: 24, toJSON: () => ({}),
  });
  const probe = new DropdownMenu();
  probe.show(
    anchored,
    [
      { label: "Agent", description: "Plan, search, build anything", selected: true, onClick: () => undefined },
      { label: "Plan", onClick: () => undefined },
    ],
    undefined,
    { skin: "composer", className: "ws-test-menu", placement: "above", offsetX: -6 },
  );
  // The earlier menu from `dropdown` is still open, so the probe's is the last one.
  const menu = [...window.document.querySelectorAll(".menu-popup")].at(-1);
  const rows = itemsOf(menu);
  check(
    "the composer skin adds its classes beside the shared ones",
    menu?.classList.contains("menu") === true &&
    menu.classList.contains("menu-popup") &&
    menu.classList.contains("menu-composer") &&
    menu.classList.contains("scrollbar-menu"),
  );
  check("an options className lands on the menu", menu?.classList.contains("ws-test-menu") === true);
  check(
    "a description sits under its label in one text column",
    rows[0]?.querySelector(".menu-item__text > .menu-item__label")?.textContent === "Agent" &&
    rows[0]?.querySelector(".menu-item__text > .menu-item__description")?.textContent ===
    "Plan, search, build anything",
  );
  check(
    "a row without a description keeps the bare label",
    rows[1]?.querySelector(".menu-item__text") === null &&
    rows[1]?.querySelector(":scope > .menu-item__label")?.textContent === "Plan",
  );
  check(
    "the selected row's check is a codicon, not a text glyph",
    rows[0]?.querySelector(".menu-item__check svg") !== null &&
    rows[0]?.querySelector(".menu-item__check")?.textContent === "",
  );
  check(
    "an above placement with an offset opens at the trigger's left minus 6px",
    menu?.style.left === "34px" && menu?.style.right === "auto",
  );
  check(
    "an above placement sits over the trigger, not under it",
    Number.parseFloat(menu?.style.top ?? "999") < 200,
  );
  probe.dispose();
  anchored.remove();
}

{
  const anchored = window.document.createElement("button");
  anchored.type = "button";
  window.document.body.appendChild(anchored);
  let right = 0;
  anchored.getBoundingClientRect = () => ({
    x: right - 30, y: 20, left: right - 30, right, top: 20, bottom: 44, width: 30, height: 24, toJSON: () => ({}),
  });
  const width = Object.getOwnPropertyDescriptor(window.HTMLElement.prototype, "offsetWidth");
  Object.defineProperty(window.HTMLElement.prototype, "offsetWidth", {
    configurable: true,
    get() {
      return this.classList.contains("ws-test-wide") ? 258 : 0;
    },
  });
  const innerWidth = window.innerWidth;
  const placed = (viewport, edge, options = {}) => {
    window.innerWidth = viewport;
    right = edge;
    const probe = new DropdownMenu();
    probe.show(anchored, [{ label: "Only", onClick: () => undefined }], undefined, {
      className: "ws-test-wide",
      ...options,
    });
    const menu = [...window.document.querySelectorAll(".ws-test-wide")].at(-1);
    const edges = [menu?.style.left, menu?.style.right];
    probe.dispose();
    return edges;
  };
  const roomy = placed(400, 380);
  const narrow = placed(220, 160);
  const after = { from: "right", offsetX: 3, inset: 12 };
  const shifted = placed(400, 380, after);
  const spare = placed(1000, 80, after);
  const squeezed = placed(220, 160, after);
  window.innerWidth = 1000;
  right = 980;
  const following = new DropdownMenu();
  following.show(anchored, [{ label: "Only", onClick: () => undefined }], undefined, {
    className: "ws-test-wide",
    ...after,
  });
  const followed = [...window.document.querySelectorAll(".ws-test-wide")].at(-1);
  const beforeResize = followed?.style.left;
  window.innerWidth = 600;
  right = 580;
  window.dispatchEvent(new window.Event("resize"));
  const afterResize = followed?.style.left;
  following.dispose();
  window.innerWidth = innerWidth;
  Object.defineProperty(window.HTMLElement.prototype, "offsetWidth", width);
  anchored.remove();
  check(
    "a menu that would overflow the right edge lines its right edge up with the trigger's, and never starts left of 4px",
    JSON.stringify([roomy, narrow]) === JSON.stringify([["122px", "auto"], ["4px", "auto"]]),
  );
  check(
    "a menu that starts past the trigger's right edge shifts to stay its inset inside the window",
    JSON.stringify([shifted, spare, squeezed]) ===
    JSON.stringify([["130px", "auto"], ["83px", "auto"], ["12px", "auto"]]),
  );
  check(
    "an open menu follows its trigger when the window resizes",
    JSON.stringify([beforeResize, afterResize]) === JSON.stringify(["730px", "330px"]),
  );
}

{
  // The plain skin is untouched: the text check, no composer classes.
  const plain = new DropdownMenu();
  plain.show(trigger, [{ label: "One", selected: true, onClick: () => undefined }]);
  const last = [...window.document.querySelectorAll(".menu-popup")].at(-1);
  check(
    "the default skin keeps the text check and no composer class",
    last?.classList.contains("menu-composer") === false &&
    itemsOf(last)[0]?.querySelector(".menu-item__check")?.textContent === "✓",
  );
  plain.dispose();
}

{
  const rows = new DropdownMenu();
  const anchor = window.document.createElement("button");
  window.document.body.appendChild(anchor);
  const opened = [];
  rows.show(anchor, [
    {
      label: "Row",
      title: "Row tip",
      onClick: () => undefined,
      onContextMenu: (row, point) => opened.push([row, point.x, point.y]),
    },
  ]);
  const [row] = itemsOf(window.document.querySelector(`#${anchor.getAttribute("aria-controls")}`));
  row?.dispatchEvent(new window.MouseEvent("contextmenu", { bubbles: true, clientX: 7, clientY: 9 }));
  row?.dispatchEvent(new window.KeyboardEvent("keydown", { bubbles: true, key: "F10", shiftKey: true }));
  check(
    "a row shows its title and hands a right click and Shift+F10 to its context callback",
    row?.title === "Row tip" &&
    opened.length === 2 &&
    opened[0][0] === row &&
    opened[0][1] === 7 &&
    opened[0][2] === 9 &&
    opened[1][0] === row,
  );
  rows.dispose();
  anchor.remove();
}

{
  const keyed = new DropdownMenu();
  const anchor = window.document.createElement("button");
  window.document.body.appendChild(anchor);
  keyed.show(anchor, [{ label: "First", onClick: () => undefined }]);
  const focused = window.document.activeElement;
  const press = new window.MouseEvent("mousedown", { bubbles: true, cancelable: true });
  anchor.dispatchEvent(press);
  const tab = new window.KeyboardEvent("keydown", { bubbles: true, cancelable: true, key: "Tab" });
  focused?.dispatchEvent(tab);
  const backward = new window.KeyboardEvent("keydown", {
    bubbles: true,
    cancelable: true,
    key: "Tab",
    shiftKey: true,
  });
  focused?.dispatchEvent(backward);
  check(
    "a press on the trigger keeps the focus in the menu, and Tab in a menu is canceled and leaves the menu open with its focus, and Shift+Tab is not, as Cursor's menus do",
    press.defaultPrevented &&
    keyed.isOpen &&
    tab.defaultPrevented &&
    !backward.defaultPrevented &&
    window.document.activeElement === focused,
  );
  keyed.dispose();
  anchor.remove();
  const panel = window.document.createElement("div");
  window.document.body.appendChild(panel);
  keyed.show(panel, [{ label: "First", onClick: () => undefined }]);
  const inPanel = new window.MouseEvent("mousedown", { bubbles: true, cancelable: true });
  panel.dispatchEvent(inPanel);
  check("a press on a trigger that is no button is left alone", keyed.isOpen && !inPanel.defaultPrevented);
  keyed.dispose();
  panel.remove();
}

{
  const outer = new DropdownMenu();
  const inner = new DropdownMenu();
  const outerAnchor = window.document.createElement("button");
  const elsewhere = window.document.createElement("button");
  window.document.body.append(outerAnchor, elsewhere);
  outer.show(
    outerAnchor,
    [
      { label: "Row", onClick: () => undefined },
      { label: "Other", onClick: () => undefined },
    ],
    undefined,
    { label: "Outer menu" },
  );
  const outerPopup = window.document.querySelector(`#${outerAnchor.getAttribute("aria-controls")}`);
  const [row, other] = itemsOf(outerPopup);
  inner.show(row, [{ label: "Inner", onClick: () => undefined }], { x: 1, y: 1 });
  const innerPopup = window.document.querySelector(`#${row.getAttribute("aria-controls")}`);
  innerPopup?.dispatchEvent(new window.PointerEvent("pointerdown", { bubbles: true }));
  const pressInChild = outer.isOpen && inner.isOpen && innerPopup?.id !== outerPopup?.id;
  window.document.activeElement?.dispatchEvent(
    new window.KeyboardEvent("keydown", { bubbles: true, key: "Escape" }),
  );
  const escapeInChild = outer.isOpen && !inner.isOpen && window.document.activeElement === row;
  inner.show(row, [{ label: "Inner", onClick: () => undefined }], { x: 1, y: 1 });
  other.dispatchEvent(new window.PointerEvent("pointerdown", { bubbles: true }));
  other.focus();
  const pressInParent = outer.isOpen && !inner.isOpen;
  elsewhere.focus();
  check(
    "a menu opened from inside another keeps it open, has its own id, and closes alone on Escape or a press in the other",
    pressInChild && escapeInChild && pressInParent,
  );
  check(
    "a menu takes the label it is given and closes once the focus leaves it",
    outerPopup?.getAttribute("aria-label") === "Outer menu" && !outer.isOpen,
  );
  outer.dispose();
  inner.dispose();
  outerAnchor.remove();
  elsewhere.remove();
}

{
  const dup = new DropdownMenu();
  const anchor = window.document.createElement("button");
  window.document.body.append(anchor);
  dup.show(anchor, [
    { label: "One", key: "k", onClick: () => undefined },
    { label: "Two", key: "other", onClick: () => undefined },
  ]);
  const popup = window.document.querySelector(`#${anchor.getAttribute("aria-controls")}`);
  const firstBefore = itemsOf(popup)[0];
  dup.update([
    { label: "One", key: "k", onClick: () => undefined },
    { label: "One", key: "k", onClick: () => undefined },
  ]);
  const rowsAfter = itemsOf(popup);
  check(
    "update with duplicate keys renders distinct buttons without reusing one node twice",
    rowsAfter.length === 2 && rowsAfter[0] === firstBefore && rowsAfter[1] !== firstBefore,
  );
  dup.dispose();
  anchor.remove();
}

{
  const chained = new DropdownMenu();
  const anchor = window.document.createElement("button");
  window.document.body.append(anchor);
  chained.show(anchor, [
    {
      label: "First",
      onClick: () => {
        chained.show(anchor, [{ label: "Second", onClick: () => undefined }]);
      },
    },
  ]);
  const firstPopup = window.document.querySelector(`#${anchor.getAttribute("aria-controls")}`);
  itemsOf(firstPopup)[0]?.click();
  const secondPopup = window.document.querySelector(`#${anchor.getAttribute("aria-controls")}`);
  check(
    "an item click that opens a follow-up menu on the same DropdownMenu keeps the new menu open",
    chained.isOpen &&
    secondPopup !== null &&
    secondPopup !== firstPopup &&
    itemsOf(secondPopup).map((button) => button.textContent).join(",") === "Second",
  );
  chained.dispose();
  anchor.remove();
}

// --- dispose() closes the open menu ------------------------------------------

{
  dropdown.show(otherTrigger, [{ label: "Other", onClick: () => undefined }]);
  check("a menu is open before dispose", menuEl() !== null);
  dropdown.dispose();
  check("dispose closes the open menu", menuEl() === null);
  check("dispose restores the trigger's aria state", otherTrigger.getAttribute("aria-expanded") === null);
}

if (failures.length > 0) {
  console.error(`workshop-dropdown: ${failures.length} failure(s)`);
  for (const failure of failures) console.error(`  - ${failure}`);
  process.exit(1);
}
console.log("workshop-dropdown: all assertions passed");
