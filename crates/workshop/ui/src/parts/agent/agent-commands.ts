// The agent pane's commands, as plain functions over the dock: open or hide
// the chat, start a chat (reusing an empty one), stop the running turn,
// close and cycle the chat tabs, rename one, show the chat history and
// delete a chat from it, and open the composer's menus.
// agent.contribution.ts registers them as actions with their keybindings;
// the pane header's buttons and its "..." menu run the same actions.
//
// This module is eager and the panel is a lazy chunk, so every command
// reaches a chat through the dock and its structural handle
// (agent-handle.ts), never the panel class. A chat whose chunk has not
// loaded yet has no handle, and the commands that need one wait for the
// chunk (loadPanelType) before they act.

import type { IDockviewPanel } from "dockview";

import { DropdownMenu, type DropdownItem } from "@workshop/look/dropdown";
import { DOCK, loadPanelType } from "@workshop/platform/panel-registry";
import { getService, getServiceOrNull } from "@workshop/platform/service-registry";
import { TOAST_STACK } from "../../services/toast-service";
import { closeActiveEditor, closeOtherEditors } from "../layout/panel-close";
import { setTabName, tabNameOf } from "../layout/tab-names";
import { groupOfZone, openInZone, setZoneVisibility, zoneOfPanel } from "../layout/zones";
import { showPanelDialog } from "../shared/panel-dialog";
import { agentHandleOf, type AgentPanelHandle } from "./agent-handle";
import type { ResumableConversation } from "../../services/protocol";
import type { OpenChats } from "./agent-panel";

/** The panel type the chat tabs are. */
const AGENT_TYPE = "agent";

/** The pane header's "..." menu. */
export const AGENT_PANE_MENU = "workbench/agentPane/more";

/** Every chat tab in the dock, in dock order. */
export function agentPanels(): IDockviewPanel[] {
  return getService(DOCK).panels.filter((panel) => panel.api.component === AGENT_TYPE);
}

/** The loaded handle behind a chat tab, or null while its chunk is loading. */
function handleOf(panel: IDockviewPanel): AgentPanelHandle | null {
  return agentHandleOf(panel.view.content);
}

/** The active panel when it is a chat tab. */
function activeAgentPanel(): IDockviewPanel | undefined {
  const active = getService(DOCK).activePanel;
  return active !== undefined && active.api.component === AGENT_TYPE ? active : undefined;
}

/** The chat tab a `{ panelId }` argument names, else the active one. */
function targetPanel(arg: unknown): IDockviewPanel | undefined {
  if (typeof arg === "object" && arg !== null && "panelId" in arg && typeof arg.panelId === "string") {
    const named = getService(DOCK).getPanel(arg.panelId);
    return named !== undefined && named.api.component === AGENT_TYPE ? named : undefined;
  }
  return activeAgentPanel();
}

/**
 * Focuses a chat's composer, waiting for the chunk when the chat is still
 * loading. A failed chunk load is dropped on purpose: the chat's own
 * placeholder shares this load (loadPanelType memoizes the in-flight promise)
 * and already shows the error in the pane (LazyPanel in panel-types.ts), and
 * with no panel there is nothing to focus. A throw from `focusInput` is not a
 * load failure and is left to surface.
 */
function focusChat(panel: IDockviewPanel): void {
  void loadPanelType(AGENT_TYPE).then(
    () => {
      handleOf(panel)?.focusInput();
    },
    () => undefined,
  );
}

/** Shows the right zone when the chat pane was hidden. */
function revealChatPane(): void {
  const group = groupOfZone("right");
  if (group !== undefined && !group.api.isVisible) {
    setZoneVisibility("right", true);
  }
}

/** Hides the chat pane (the right zone's group stays live, with its tabs). */
export function hideChatPane(): void {
  setZoneVisibility("right", false);
}

/** A fresh chat tab in the right zone. */
function openNewChat(): IDockviewPanel {
  return openInZone(AGENT_TYPE, { instance: window.crypto.randomUUID() });
}

/**
 * Open Chat (Ctrl+L, Ctrl+I): with focus in a chat, hides the pane;
 * otherwise reveals it, makes a chat active (opening one when none
 * exists), and focuses its composer.
 */
export function openChat(): void {
  const chats = agentPanels();
  if (chats.some((panel) => handleOf(panel)?.hasFocus() === true)) {
    hideChatPane();
    return;
  }
  const group = groupOfZone("right");
  const active = group?.activePanel;
  const target =
    active !== undefined && active.api.component === AGENT_TYPE
      ? active
      : chats.find((panel) => zoneOfPanel(panel) === "right");
  if (target === undefined) {
    focusChat(openNewChat());
    return;
  }
  revealChatPane();
  target.api.setActive();
  focusChat(target);
}

/**
 * New Chat and New Chat Tab (Ctrl+Shift+L, Ctrl+Shift+I, Ctrl+T, Ctrl+N,
 * and the header's +): reuses the active chat when it is empty, else the
 * first empty one, else opens a new tab. The pane is revealed and the
 * composer focused either way.
 */
export function newChat(): void {
  const chats = agentPanels();
  const active = activeAgentPanel();
  const empties = chats.filter((panel) => handleOf(panel)?.isEmpty() === true);
  const reused = active !== undefined && empties.includes(active) ? active : empties[0];
  if (reused === undefined) {
    focusChat(openNewChat());
    return;
  }
  revealChatPane();
  reused.api.setActive();
  focusChat(reused);
}

export function showChatHistory(trigger?: HTMLElement): void {
  if (history.isOpen) {
    if (trigger !== undefined) {
      history.close(true);
    }
    return;
  }
  const shown = groupOfZone("right")?.activePanel;
  const target =
    activeAgentPanel() ??
    (shown !== undefined && shown.api.component === AGENT_TYPE ? shown : agentPanels()[0]);
  if (target === undefined) {
    getServiceOrNull(TOAST_STACK)?.show(NO_CHAT, "info");
    return;
  }
  const anchor = trigger ?? historyButton();
  if (anchor === undefined || groupOfZone("right")?.api.isVisible !== true) {
    return;
  }
  const focused = document.activeElement;
  const returnTo =
    trigger === undefined && focused instanceof HTMLElement && focused !== document.body
      ? focused
      : undefined;
  void loadPanelType(AGENT_TYPE).then(
    () => {
      const handle = handleOf(target);
      if (
        handle === null ||
        !anchor.isConnected ||
        !agentPanels().includes(target) ||
        groupOfZone("right")?.api.isVisible !== true
      ) {
        return;
      }
      const apply = showHistory(anchor, target, handle, handle.chats(), returnTo);
      void handle.listChats().then(apply);
    },
    () => undefined,
  );
}

let historyTarget: IDockviewPanel | null = null;

let historyChats: readonly ResumableConversation[] = [];

let pendingChats: readonly ResumableConversation[] | null = null;

let applyChats: ((chats: readonly ResumableConversation[]) => void) | null = null;

let chatsWatch: { dispose(): void } | null = null;

function flushHeld(): void {
  setTimeout(() => {
    if (pendingChats !== null) {
      applyChats?.(pendingChats);
    }
  }, 0);
}

let hideWatch: { dispose(): void } | null = null;

const NO_CHAT = "No active composer found. Start a new chat to view history.";

const NO_CHATS = "No matching agents";

const GONE = "That chat was deleted.";

export const SOCKET_DOWN = "The agent socket is down; it reconnects by itself. Try again shortly.";

const history = new DropdownMenu();

const rowActions = new DropdownMenu();

function historyButton(): HTMLElement | undefined {
  return (
    document.querySelector<HTMLElement>(
      '[data-ws-zone="right"] .ws-pane-header__button[aria-label="Chat History"]',
    ) ?? undefined
  );
}

function showHistory(
  anchor: HTMLElement,
  target: IDockviewPanel,
  handle: AgentPanelHandle,
  chats: readonly ResumableConversation[],
  returnTo: HTMLElement | undefined,
): (chats: readonly ResumableConversation[]) => void {
  rowActions.close();
  history.close();
  historyTarget = target;
  historyChats = chats;
  const apply = (next: readonly ResumableConversation[]): void => {
    if (!history.isOpen || historyTarget !== target || applyChats !== apply) {
      return;
    }
    if (rowActions.isOpen) {
      pendingChats = next;
      return;
    }
    pendingChats = null;
    if (JSON.stringify(next) !== JSON.stringify(historyChats)) {
      historyChats = next;
      history.update(historyItems(next, handle));
    }
  };
  history.show(anchor, historyItems(chats, handle), undefined, {
    skin: "composer",
    className: "ws-chat-history",
    label: "Agent history",
    from: "right",
    offsetX: 3,
    offsetY: 12,
    inset: 12,
    returnTo,
    onClose: () => {
      chatsWatch?.dispose();
      chatsWatch = null;
      pendingChats = null;
      applyChats = null;
    },
  });
  applyChats = apply;
  chatsWatch = handle.watchChats(apply);
  hideWatch?.dispose();
  hideWatch =
    groupOfZone("right")?.api.onDidVisibilityChange((event) => {
      if (!event.isVisible) {
        rowActions.close();
        history.close();
      }
    }) ?? null;
  return apply;
}

function historyItems(
  chats: readonly ResumableConversation[],
  via: AgentPanelHandle,
): DropdownItem[] {
  if (chats.length === 0) {
    return [{ label: NO_CHATS, onClick: () => historyButton()?.focus() }];
  }
  return chats.map((chat) => ({
    label: chat.title,
    description: chat.agent,
    title: chat.title,
    key: chat.session,
    current: chat.session === (via.sessionId() ?? via.lastSession()),
    onClick: () => {
      if (via.isListed(chat.session)) {
        openChats.show(chat.session, null);
      } else {
        historyButton()?.focus();
        getServiceOrNull(TOAST_STACK)?.show(GONE, "error");
      }
    },
    onContextMenu: (row, point) =>
      rowActions.show(
        row,
        [
          {
            label: "Delete",
            title: "Delete chat",
            danger: true,
            onClick: () => deleteChat(chat.session, via),
          },
        ],
        { x: point.x, y: point.y + 4 },
        {
          skin: "composer",
          onClose: flushHeld,
        },
      ),
  }));
}

function deleteChat(session: string, via: AgentPanelHandle): void {
  history.close();
  historyButton()?.focus();
  if (!openChats.remove(session, null) && !via.discardChat(session)) {
    getServiceOrNull(TOAST_STACK)?.show(SOCKET_DOWN, "error");
  }
}

export function revealChatOf(session: string, except: AgentPanelHandle, reveal: boolean): boolean {
  const panel = chatOf(session, except);
  if (panel === undefined) {
    return false;
  }
  if (reveal) {
    if (zoneOfPanel(panel) === "right") {
      revealChatPane();
    }
    panel.api.setActive();
    focusChat(panel);
  }
  const closing = agentPanels().find((candidate) => handleOf(candidate) === except);
  if (closing !== undefined) {
    void closeActiveEditor({ panelId: closing.id });
  }
  return true;
}

export const openChats: OpenChats = {
  show: (session, except) => {
    const held = chatOf(session, except) ?? releasedOf(session, except);
    if (held !== undefined) {
      handleOf(held)?.retry();
    }
    const panel = held ?? openInZone(AGENT_TYPE, { instance: window.crypto.randomUUID(), session });
    if (zoneOfPanel(panel) === "right") {
      revealChatPane();
    }
    panel.api.setActive();
    focusChat(panel);
  },
  remove: (session, except) => {
    const panel = chatOf(session, except) ?? releasedOf(session, except);
    if (panel === undefined) {
      return false;
    }
    if (handleOf(panel)?.deleteConversation() !== true) {
      getServiceOrNull(TOAST_STACK)?.show(SOCKET_DOWN, "error");
    }
    return true;
  },
  closeIfOthers: (except) => {
    const chats = agentPanels();
    const closing = chats.find((candidate) => handleOf(candidate) === except);
    if (closing === undefined || chats.length < 2) {
      return false;
    }
    void closeActiveEditor({ panelId: closing.id });
    return true;
  },
};

function chatOf(session: string, except: AgentPanelHandle | null): IDockviewPanel | undefined {
  return agentPanels().find((candidate) => {
    const handle = handleOf(candidate);
    return handle !== null && handle !== except && handle.sessionId() === session;
  });
}

function releasedOf(session: string, except: AgentPanelHandle | null): IDockviewPanel | undefined {
  return agentPanels().find((candidate) => {
    const handle = handleOf(candidate);
    return (
      handle !== null &&
      handle !== except &&
      handle.sessionId() === null &&
      handle.lastSession() === session
    );
  });
}

export function releaseChat(closing: IDockviewPanel): void {
  if (closing === historyTarget) {
    rowActions.close();
    history.close();
    historyTarget = null;
  }
  if (closing.api.component === AGENT_TYPE) {
    handleOf(closing)?.closeConversation();
  }
}

/** Stop (Ctrl+Shift+Backspace): cancels the active chat's running turn. */
export function stopTurn(): void {
  const active = activeAgentPanel();
  if (active !== undefined) {
    handleOf(active)?.cancelTurn();
  }
}

/** Voice Input (Ctrl+Shift+Space): starts or ends a dictation take in the active chat. */
export function toggleVoiceInput(): void {
  const active = activeAgentPanel();
  if (active !== undefined) {
    handleOf(active)?.toggleVoiceInput();
  }
}

/** Ctrl+. and Ctrl+/ : the active chat's mode and model menus. */
export function openModeMenu(): void {
  const active = activeAgentPanel();
  if (active !== undefined) {
    handleOf(active)?.openModeMenu();
  }
}

export function openModelMenu(): void {
  const active = activeAgentPanel();
  if (active !== undefined) {
    handleOf(active)?.openModelMenu();
  }
}

/** Ctrl+[ and Ctrl+]: the next or previous chat tab in the active chat's group, wrapping. */
export function cycleChatTab(step: 1 | -1): void {
  const active = activeAgentPanel();
  if (active === undefined) {
    return;
  }
  const chats = active.group.panels.filter((panel) => panel.api.component === AGENT_TYPE);
  const index = chats.indexOf(active);
  const next = chats[(index + step + chats.length) % chats.length];
  if (next !== undefined && next !== active) {
    next.api.setActive();
    focusChat(next);
  }
}

/** Close Tab (Ctrl+W): closes the named chat tab, else the active one. */
export async function closeChatTab(arg?: unknown): Promise<void> {
  const target = targetPanel(arg);
  if (target !== undefined) {
    await closeActiveEditor({ panelId: target.id });
  }
}

/** Close Other Tabs: closes the group's other tabs around the named chat, else the active one. */
export async function closeOtherChatTabs(arg?: unknown): Promise<void> {
  const target = targetPanel(arg);
  if (target !== undefined) {
    await closeOtherEditors({ panelId: target.id });
  }
}

/** Close All Tabs: closes every chat tab in the active chat's group, one at a time. */
export async function closeAllChatTabs(arg?: unknown): Promise<void> {
  const target = targetPanel(arg);
  if (target === undefined) {
    return;
  }
  const chats = target.group.panels.filter((panel) => panel.api.component === AGENT_TYPE);
  for (const panel of chats) {
    if (!(await closeActiveEditor({ panelId: panel.id }))) {
      return;
    }
  }
}

/**
 * Closing the last chat tab hides the right zone. The close path announces
 * each panel it closes; when a chat was the last thing in the zone, the
 * rebuilt empty group is hidden, not left as a blank strip.
 */
export function hidePaneWhenEmpty(closed: IDockviewPanel): void {
  if (closed.api.component !== AGENT_TYPE) {
    return;
  }
  const group = groupOfZone("right");
  if (group !== undefined && group.panels.length === 0 && group.api.isVisible) {
    hideChatPane();
  }
}

/**
 * Rename Chat (the tab menu): asks for a name in the form modal, prefilled
 * with the current one. The name lasts for the session only.
 */
export function renameChat(arg?: unknown): void {
  const target = targetPanel(arg);
  if (target === undefined) {
    return;
  }
  const panelId = target.id;
  showPanelDialog({
    container: document.body,
    classPrefix: "ws-chat-rename",
    titleId: "ws-chat-rename-title",
    title: "Rename Chat",
    message: "Enter new chat name",
    skin: "form",
    field: {
      id: "ws-chat-rename-name",
      label: "Chat name",
      placeholder: "Chat name",
      value: tabNameOf(panelId) ?? target.api.title ?? "",
    },
    buttons: [
      { label: "Cancel", run: () => undefined },
      {
        label: "Rename",
        primary: true,
        requiresValue: true,
        run: (name) => setTabName(panelId, name),
      },
    ],
  });
}
