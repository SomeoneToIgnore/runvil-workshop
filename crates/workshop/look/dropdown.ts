// The floating action menu for the Workshop family's UIs: a list of
// action buttons anchored below (or, at the viewport's bottom edge,
// above) a trigger element, rendered on the `.menu` / `.menu-item`
// surface from dropdown.css. The workshop's mode chip and model picker
// use it.
//
// Ported from the vendored murm-ui dropdown, cut to what the consumers
// use: no disabled items, no alignment or width options, and the
// open-menu handle lives on an instance the owner disposes instead of
// in module state.
//
// Derived from murm-ui 0.2.0 `components/dropdown.ts`, copyright (c) 2026
// Lev Morozov, MIT License; the full notice is in THIRD_PARTY_NOTICES.md.

import "./dropdown.css";

import { ICON_CHECK } from "./icons";

/** One action row in a dropdown menu. */
export interface DropdownItem {
  label: string;
  /** A second line under the label, in the composer skin's quieter tier. */
  description?: string;
  iconHtml?: string;
  selected?: boolean;
  danger?: boolean;
  title?: string;
  key?: string;
  current?: boolean;
  onClick: () => void;
  onContextMenu?: (row: HTMLElement, point: Readonly<{ x: number; y: number }>) => void;
}

/** How one menu opens. Every field is optional; the default is the shared action menu. */
export interface DropdownOptions {
  /**
   * `composer` is the menu surface of the composer's mode, model, and
   * `@` menus: #181818 with a 15% border, a 6px radius, 2px padding, 12px
   * rows, a highlight instead of a selected fill, and a check-only
   * selection mark drawn as a codicon.
   */
  readonly skin?: "composer";
  /** An extra class on the menu, so the owner can size it. */
  readonly className?: string;
  /** Which side of the trigger the menu opens on; default below, flipping above at the bottom edge. */
  readonly placement?: "above" | "below";
  /** Pixels added to the trigger's left edge (negative moves left); default 0. */
  readonly offsetX?: number;
  readonly offsetY?: number;
  readonly from?: "left" | "right";
  readonly inset?: number;
  readonly returnTo?: HTMLElement;
  readonly onClose?: () => void;
  readonly label?: string;
}

/**
 * Shows floating menus of action buttons. An instance owns at most one
 * open menu: showing another closes the first, and showing from the same
 * trigger toggles the open one closed. The menu closes on an outside
 * pointer press, Escape (restoring the trigger's focus), Tab, or an item
 * activation; ArrowUp/ArrowDown/Home/End move focus through the items.
 */
export class DropdownMenu {
  private readonly itemOf = new WeakMap<HTMLButtonElement, DropdownItem>();
  private active: {
    trigger: HTMLElement;
    update: (items: readonly DropdownItem[]) => void;
    close: (restoreFocus?: boolean) => void;
  } | null = null;

  /** Whether this instance has a menu open. */
  get isOpen(): boolean {
    return this.active !== null;
  }

  /** Opens a menu of `items` anchored to `trigger`. */
  show(
    trigger: HTMLElement,
    items: readonly DropdownItem[],
    point?: Readonly<{ x: number; y: number }>,
    options: DropdownOptions = {},
  ): void {
    if (this.active !== null) {
      const wasSameTrigger = this.active.trigger === trigger;
      this.active.close(wasSameTrigger);
      if (wasSameTrigger && point === undefined) {
        return;
      }
    }

    const menu = document.createElement("div");
    menu.className = "menu menu-popup";
    if (options.skin === "composer") {
      menu.classList.add("menu-composer", "scrollbar-menu");
    }
    if (options.className !== undefined) {
      menu.classList.add(...options.className.split(" ").filter((name) => name !== ""));
    }
    menuIds += 1;
    menu.id = `menu-popup-${menuIds}`;
    menu.tabIndex = -1;
    menu.setAttribute("role", "menu");
    menu.setAttribute("aria-orientation", "vertical");
    if (options.label !== undefined) {
      menu.setAttribute("aria-label", options.label);
    }

    let buttons = this.itemButtons(items, options);
    let keys = items.map((item) => item.key);
    const gap = options.offsetY ?? 4;
    menu.append(...buttons);

    // The trigger's popup wiring is restored on close, so a trigger that
    // had its own aria state gets it back.
    const previousHasPopup = trigger.getAttribute("aria-haspopup");
    const previousExpanded = trigger.getAttribute("aria-expanded");
    const previousControls = trigger.getAttribute("aria-controls");
    trigger.setAttribute("aria-haspopup", "menu");
    trigger.setAttribute("aria-expanded", "true");
    trigger.setAttribute("aria-controls", menu.id);

    document.body.appendChild(menu);

    // Fixed positioning against the viewport: below the trigger, flipped
    // above when the menu would overflow the bottom edge, right-aligned
    // to the trigger when it would overflow the right edge.
    const place = (): void => {
      const triggerRect = trigger.getBoundingClientRect();
      const menuWidth = menu.offsetWidth;
      const menuHeight = menu.offsetHeight;
      if (point !== undefined) {
        menu.style.left = `${Math.max(4, Math.min(point.x, window.innerWidth - menuWidth - 4))}px`;
        menu.style.right = "auto";
        menu.style.top = `${Math.max(4, Math.min(point.y, window.innerHeight - menuHeight - 4))}px`;
      } else if (
        options.placement === "above" ||
        triggerRect.bottom + gap + menuHeight > window.innerHeight
      ) {
        menu.style.top = `${Math.max(4, triggerRect.top - menuHeight - gap)}px`;
      } else {
        menu.style.top = `${triggerRect.bottom + gap}px`;
      }
      if (point === undefined) {
        const edge = options.from === "right" ? triggerRect.right : triggerRect.left;
        const left = edge + (options.offsetX ?? 0);
        if (options.inset !== undefined) {
          const inset = options.inset;
          menu.style.left = `${Math.max(inset, Math.min(left, window.innerWidth - inset - menuWidth))}px`;
          menu.style.right = "auto";
        } else if (left + menuWidth > window.innerWidth - 16) {
          menu.style.left = `${Math.max(4, triggerRect.right - menuWidth)}px`;
          menu.style.right = "auto";
        } else {
          menu.style.left = `${Math.max(0, left)}px`;
          menu.style.right = "auto";
        }
      }
    };
    place();

    const onOutsidePointerDown = (event: PointerEvent) => {
      if (!within(menu, event.target) && !trigger.contains(event.target as Node)) {
        const hadFocus = menu.contains(document.activeElement);
        this.close();
        if (hadFocus && trigger.isConnected && trigger.closest(".menu-popup") !== null) {
          trigger.focus({ preventScroll: true });
        }
      }
    };
    const onFocusOut = (event: FocusEvent) => {
      if (!within(menu, event.relatedTarget)) {
        this.close();
      }
    };
    const onTriggerMouseDown = (event: MouseEvent) => {
      if (point === undefined && trigger instanceof HTMLButtonElement) {
        event.preventDefault();
      }
    };
    const onEscape = (event: KeyboardEvent) => {
      if (event.key === "Escape" && menu.contains(document.activeElement)) {
        event.preventDefault();
        this.close(true);
      }
    };
    const focusItem = (offset: number) => {
      if (buttons.length === 0) {
        return;
      }
      const currentIndex = buttons.indexOf(document.activeElement as HTMLButtonElement);
      const nextIndex = currentIndex === -1 ? 0 : (currentIndex + offset + buttons.length) % buttons.length;
      buttons[nextIndex]?.focus();
    };
    const onMenuKeydown = (event: KeyboardEvent) => {
      if (event.key === "ArrowDown") {
        event.preventDefault();
        focusItem(1);
      } else if (event.key === "ArrowUp") {
        event.preventDefault();
        focusItem(-1);
      } else if (event.key === "Home") {
        event.preventDefault();
        buttons[0]?.focus();
      } else if (event.key === "End") {
        event.preventDefault();
        buttons[buttons.length - 1]?.focus();
      } else if (
        event.key === "Tab" &&
        !event.shiftKey &&
        !event.ctrlKey &&
        !event.altKey &&
        !event.metaKey
      ) {
        event.preventDefault();
      }
    };
    menu.addEventListener("keydown", onMenuKeydown);
    menu.focus();
    menu.addEventListener("focusout", onFocusOut);
    trigger.addEventListener("mousedown", onTriggerMouseDown);
    document.addEventListener("pointerdown", onOutsidePointerDown);
    document.addEventListener("keydown", onEscape);
    const onResize = (): void => {
      if (point === undefined) {
        place();
      } else {
        entry.close(menu.contains(document.activeElement));
      }
    };
    window.addEventListener("resize", onResize);
    let pressing: "pointer" | "key" | undefined;
    let waits = false;
    let released: ReturnType<typeof setTimeout> | undefined;
    let held: readonly DropdownItem[] | undefined;
    const expanded = (): boolean => buttons.some((button) => button.getAttribute("aria-expanded") === "true");
    const flush = (): void => {
      if (pressing !== undefined) {
        return;
      }
      const next = held;
      held = undefined;
      if (next !== undefined) {
        entry.update(next);
      }
    };
    const settle = (): void => {
      if (pressing === undefined) {
        return;
      }
      pressing = undefined;
      clearTimeout(released);
      released = undefined;
      if (held !== undefined) {
        setTimeout(flush);
      }
    };
    const press = (by: "pointer" | "key"): void => {
      clearTimeout(released);
      released = undefined;
      pressing = by;
    };
    const onMenuPointerDown = (event: PointerEvent): void => {
      press("pointer");
      waits = event.pointerType === "touch" || event.pointerType === "pen" || event.button !== 0;
    };
    const onMenuSpaceDown = (event: KeyboardEvent): void => {
      if (
        event.key === " " &&
        !event.repeat &&
        !event.metaKey &&
        buttons.includes(event.target as HTMLButtonElement)
      ) {
        press("key");
      }
    };
    let collapse: MutationObserver | undefined;
    const watchCollapse = (): void => {
      collapse ??= new MutationObserver(() => {
        if (held !== undefined && !expanded()) {
          setTimeout(flush);
        }
      });
      collapse.observe(menu, { subtree: true, attributeFilter: ["aria-expanded"] });
    };
    const onFocusElsewhere = (event: FocusEvent): void => {
      if (!within(menu, event.target) && !trigger.contains(event.target as Node)) {
        this.close();
      }
    };
    const onPointerUp = (): void => {
      if (pressing !== "pointer") {
        return;
      }
      if (waits) {
        released ??= setTimeout(settle, ACTIVATION_WAIT_MS);
      } else {
        settle();
      }
    };
    const onActivation = (): void => {
      if (pressing === "pointer" && waits) {
        settle();
      }
    };
    const onPointerMove = (event: PointerEvent): void => {
      if (pressing === "pointer" && released === undefined && event.buttons === 0) {
        settle();
      }
    };
    const onSpaceUp = (event: KeyboardEvent): void => {
      if (pressing === "key" && event.key === " ") {
        settle();
      }
    };
    menu.addEventListener("pointerdown", onMenuPointerDown);
    menu.addEventListener("keydown", onMenuSpaceDown);
    document.addEventListener("focusin", onFocusElsewhere);
    document.addEventListener("pointerup", onPointerUp, true);
    document.addEventListener("pointercancel", settle, true);
    document.addEventListener("pointermove", onPointerMove, true);
    document.addEventListener("click", onActivation, true);
    document.addEventListener("contextmenu", onActivation, true);
    document.addEventListener("auxclick", onActivation, true);
    document.addEventListener("keyup", onSpaceUp, true);
    window.addEventListener("blur", settle);

    const entry = {
      trigger,
      update: (next: readonly DropdownItem[]): void => {
        if (pressing !== undefined || held !== undefined || expanded()) {
          held = next;
          if (expanded()) {
            watchCollapse();
          }
          return;
        }
        const focused = buttons.indexOf(document.activeElement as HTMLButtonElement);
        const focusedKey = keys[focused];
        const scrolled = menu.scrollTop;
        const nextKeys = next.map((item) => item.key);
        const fresh = this.itemButtons(next, options).map((button, index) => {
          const key = nextKeys[index];
          const item = next[index];
          const old = key === undefined ? undefined : buttons[keys.indexOf(key)];
          const before = old === undefined ? undefined : this.itemOf.get(old);
          if (
            old === undefined ||
            before === undefined ||
            item === undefined ||
            old.outerHTML !== button.outerHTML ||
            (before.onContextMenu === undefined) !== (item.onContextMenu === undefined)
          ) {
            return button;
          }
          this.itemOf.set(old, item);
          return old;
        });
        const anchor = buttons[focused];
        const at = anchor === undefined ? -1 : fresh.indexOf(anchor);
        if (focused !== -1 && at === -1) {
          menu.focus({ preventScroll: true });
        }
        for (const child of [...menu.children]) {
          if (!fresh.includes(child as HTMLButtonElement)) {
            child.remove();
          }
        }
        let previous: Element | null = at === -1 ? null : (anchor ?? null);
        for (const button of fresh.slice(at + 1)) {
          const place = previous === null ? menu.firstElementChild : previous.nextElementSibling;
          if (place !== button) {
            menu.insertBefore(button, place);
          }
          previous = button;
        }
        let following: Element | null = anchor ?? null;
        for (const button of fresh.slice(0, Math.max(at, 0)).reverse()) {
          if (button.nextElementSibling !== following) {
            menu.insertBefore(button, following);
          }
          following = button;
        }
        buttons = fresh;
        keys = nextKeys;
        place();
        menu.scrollTop = scrolled;
        if (focused !== -1) {
          const kept = focusedKey === undefined ? -1 : keys.indexOf(focusedKey);
          const target = kept === -1 ? Math.min(focused, buttons.length - 1) : kept;
          if (document.activeElement !== buttons[target]) {
            buttons[target]?.focus({ preventScroll: true });
          }
          buttons[target]?.scrollIntoView?.({ block: "nearest" });
        }
      },
      close: (restoreFocus = false): void => {
        menu.removeEventListener("focusout", onFocusOut);
        document.removeEventListener("focusin", onFocusElsewhere);
        collapse?.disconnect();
        trigger.removeEventListener("mousedown", onTriggerMouseDown);
        menu.remove();
        document.removeEventListener("pointerdown", onOutsidePointerDown);
        document.removeEventListener("keydown", onEscape);
        window.removeEventListener("resize", onResize);
        menu.removeEventListener("pointerdown", onMenuPointerDown);
        menu.removeEventListener("keydown", onMenuSpaceDown);
        document.removeEventListener("pointerup", onPointerUp, true);
        document.removeEventListener("pointercancel", settle, true);
        document.removeEventListener("pointermove", onPointerMove, true);
        document.removeEventListener("click", onActivation, true);
        document.removeEventListener("contextmenu", onActivation, true);
        document.removeEventListener("auxclick", onActivation, true);
        document.removeEventListener("keyup", onSpaceUp, true);
        window.removeEventListener("blur", settle);
        clearTimeout(released);
        held = undefined;
        restoreAttribute(trigger, "aria-haspopup", previousHasPopup);
        restoreAttribute(trigger, "aria-expanded", previousExpanded);
        restoreAttribute(trigger, "aria-controls", previousControls);
        const back = options.returnTo?.isConnected === true ? options.returnTo : trigger;
        if (restoreFocus && back.isConnected) {
          back.focus();
          if (document.activeElement !== back && trigger.isConnected) {
            trigger.focus();
          }
        }
        if (this.active === entry) {
          this.active = null;
        }
        options.onClose?.();
      },
    };
    this.active = entry;
  }

  update(items: readonly DropdownItem[]): void {
    this.active?.update(items);
  }

  /** Closes the open menu, if any. */
  close(restoreFocus = false): void {
    this.active?.close(restoreFocus);
  }

  /** Closes the open menu; the owner calls this when it tears down. */
  dispose(): void {
    this.close();
  }

  private itemButtons(
    items: readonly DropdownItem[],
    options: DropdownOptions,
  ): HTMLButtonElement[] {
    const buttons: HTMLButtonElement[] = [];
    for (const item of items) {
      const button = document.createElement("button");
      button.type = "button";
      button.className =
        item.danger === true ? "menu-item menu-item--danger" : "menu-item";
      button.setAttribute("role", "menuitem");
      if (item.selected === true) {
        button.classList.add("menu-item--selected");
        button.setAttribute("aria-current", "true");
      }
      if (item.current === true) {
        button.classList.add("menu-item--current");
      }
      if (item.iconHtml !== undefined) {
        const icon = document.createElement("span");
        icon.className = "menu-item__icon";
        icon.innerHTML = item.iconHtml;
        button.appendChild(icon);
      }
      const label = document.createElement("span");
      label.className = "menu-item__label";
      label.textContent = item.label;
      if (item.description === undefined) {
        button.appendChild(label);
      } else {
        const text = document.createElement("span");
        text.className = "menu-item__text";
        const description = document.createElement("span");
        description.className = "menu-item__description";
        description.textContent = item.description;
        text.append(label, description);
        button.appendChild(text);
      }
      if (item.selected === true) {
        const check = document.createElement("span");
        check.className = "menu-item__check";
        check.setAttribute("aria-hidden", "true");
        if (options.skin === "composer") {
          // A static string from ./icons, never data.
          check.innerHTML = ICON_CHECK;
        } else {
          check.textContent = "✓";
        }
        button.appendChild(check);
      }
      this.itemOf.set(button, item);
      let contextClicked = false;
      button.addEventListener("pointerdown", () => {
        contextClicked = false;
      });
      button.addEventListener("click", (event) => {
        event.stopPropagation();
        const swallowed = contextClicked && event.detail > 0;
        contextClicked = false;
        if (swallowed) {
          return;
        }
        (this.itemOf.get(button) ?? item).onClick();
        this.close();
      });
      if (item.title !== undefined) {
        button.title = item.title;
      }
      if (item.onContextMenu !== undefined) {
        const onContextMenu = (point: { x: number; y: number }): void => {
          (this.itemOf.get(button) ?? item).onContextMenu?.(button, point);
        };
        button.addEventListener("contextmenu", (event) => {
          event.preventDefault();
          event.stopPropagation();
          contextClicked = true;
          onContextMenu({ x: event.clientX, y: event.clientY });
        });
        button.addEventListener("keydown", (event) => {
          if (event.key === "ContextMenu" || (event.key === "F10" && event.shiftKey)) {
            event.preventDefault();
            event.stopPropagation();
            const rect = button.getBoundingClientRect();
            onContextMenu({ x: rect.left, y: rect.bottom });
          }
        });
      }
      buttons.push(button);
    }
    return buttons;
  }
}

const ACTIVATION_WAIT_MS = 500;

let menuIds = 0;

function within(menu: HTMLElement, target: EventTarget | null): boolean {
  let node = target instanceof Element ? target : null;
  while (node !== null) {
    if (menu.contains(node)) {
      return true;
    }
    const popup = node.closest(".menu-popup");
    if (popup === null || popup.id === "") {
      return false;
    }
    node = document.querySelector(`[aria-controls="${popup.id}"]`);
  }
  return false;
}

function restoreAttribute(element: HTMLElement, name: string, value: string | null): void {
  if (value === null) {
    element.removeAttribute(name);
    return;
  }
  element.setAttribute(name, value);
}
