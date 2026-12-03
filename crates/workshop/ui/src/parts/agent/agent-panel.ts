// The agent-session surface as a Dockview panel: one socket and one
// panel, holding one session at a time: the last chat tab's own delete
// starts the next session on the same socket. The panel composes the wire
// (AgentSocket), the state (AgentSessionService), and the session view.

import type { GroupPanelPartInitParameters } from "dockview";
import { getServiceOrNull } from "@workshop/platform/service-registry";
import { WorkshopPart } from "@workshop/platform/workshop-part";
import { AgentSessionService } from "../../services/agent-session";
import { AgentSocket } from "../../services/agent-socket";
import type { ModelService } from "../../services/model-service";
import type { ResumableConversation } from "../../services/protocol";
import type { SpeechCaptureService } from "../../services/speech-capture";
import type { SttStatus } from "../../services/stt-status";
import { TOAST_STACK } from "../../services/toast-service";
import type { AgentPanelHandle } from "./agent-handle";
import { AgentMenu, type AgentMenuDelegate } from "./agent-menu";
import { AgentSessionView } from "./agent-session-view";

// Where the session view's dictation reports when the panel is built without
// the composition root's status port (the registry tests): messages and
// the recording LED have nowhere to land, so they land nowhere.
const SILENT_STATUS: SttStatus = {
  showLocal: () => undefined,
  setRecording: () => undefined,
};

export type RevealChat = (session: string, except: AgentPanelHandle, reveal: boolean) => boolean;

export interface OpenChats {
  show(session: string, except: AgentPanelHandle | null): void;
  remove(session: string, except: AgentPanelHandle | null): boolean;
  closeIfOthers(except: AgentPanelHandle): boolean;
}

/** The reveal of a panel built without the dock (the registry tests): no other tab exists. */
const NO_OTHER_TAB: RevealChat = () => false;

const NO_OPEN_CHATS: OpenChats = {
  show: () => undefined,
  remove: () => false,
  closeIfOthers: () => false,
};

type Intent =
  | { readonly kind: "launch" }
  | { readonly kind: "pick"; readonly session?: string }
  | { readonly kind: "resume"; readonly session: string };

const LIST_WAIT_MS = 2000;

/** The agent a new panel launches: the built-in chat, else the first one listed. */
function defaultAgent(agents: readonly string[]): string | undefined {
  return agents.includes("chat") ? "chat" : agents[0];
}

export class AgentPanel extends WorkshopPart implements AgentPanelHandle {
  private instance: string | undefined;
  private intent: Intent | null = { kind: "launch" };
  private service: AgentSessionService | null = null;
  private view: AgentSessionView | null = null;
  private menu: AgentMenu | null = null;
  private deleting: { readonly session: string; readonly connection: number } | null = null;
  private released = false;
  private readonly discarding = new Map<string, number>();
  private opened: { readonly intent: Intent; readonly connection: number } | null = null;
  // A focus asked for before the view exists lands as soon as it does.
  private focusWhenBuilt = false;

  constructor(
    private readonly status: SttStatus = SILENT_STATUS,
    private readonly modelService?: ModelService,
    private readonly speechCapture?: SpeechCaptureService,
    private readonly revealChat: RevealChat = NO_OTHER_TAB,
    private readonly openChats: OpenChats = NO_OPEN_CHATS,
  ) {
    super();
    this.element.className = "ws-agent-panel";
  }

  override init(parameters: GroupPanelPartInitParameters): void {
    const instance = parameters.params?.instance;
    this.instance = typeof instance === "string" ? instance : undefined;
    const session = parameters.params?.session;
    if (typeof session === "string") {
      this.intent = { kind: "resume", session };
    }
    super.init(parameters);
  }

  protected create(parent: HTMLElement): void {
    const socket = new AgentSocket();
    const service = new AgentSessionService(socket);
    this._register(socket);
    this._register(service);
    this.service = service;
    const view = this._register(
      new AgentSessionView(service, this.status, this.modelService, this.speechCapture, {
        instance: this.instance,
        title: () => this.panelApi?.title,
      }),
    );
    this.view = view;
    parent.appendChild(view.element);
    this._register(
      service.onDidChangeSession((frame) => {
        if (
          frame.session === this.deleting?.session &&
          service.connection > this.deleting.connection
        ) {
          this.deleting = null;
        }
        this.intent = null;
        this.released = false;
        this.hideMenu();
        this.panelApi?.updateParameters({
          instance: this.instance,
          session: frame.session,
          resume: undefined,
        });
      }),
    );
    this._register(service.onError((message) => this.refused(service, message)));
    const release = (message: string): void => {
      this.released = true;
      this.intent = null;
      if (!service.items.some((item) => item.kind !== "error")) {
        this.pick(service, message);
      }
    };
    this._register(service.onReattachRefused(release));
    this._register(
      service.onDiscardRefused(({ session, message, released }) => {
        this.discarding.delete(session);
        if (session === this.deleting?.session) {
          this.deleting = null;
        }
        if (released) {
          release(message);
          return;
        }
        if (this.menu === null || this.panelApi?.isVisible !== true) {
          getServiceOrNull(TOAST_STACK)?.show(message, "error");
        } else {
          this.menu.fail(message);
        }
      }),
    );
    this._register(
      service.onDidChangeResumable((resumable) => {
        for (const [session, connection] of this.discarding) {
          if (
            service.connection > connection ||
            !resumable.some((listed) => listed.session === session)
          ) {
            this.discarding.delete(session);
          }
        }
        this.deleted(service, resumable);
        this.act(service, resumable);
      }),
    );
    socket.connect();
    if (this.focusWhenBuilt) {
      this.focusWhenBuilt = false;
      this.focusInput();
    }
  }

  focusInput(): void {
    if (this.view === null) {
      this.focusWhenBuilt = true;
      return;
    }
    if (this.menu !== null) {
      this.menu.focus();
      return;
    }
    this.view.focusInput();
  }

  hasFocus(): boolean {
    return (
      (this.view?.hasFocus() ?? false) ||
      (this.menu?.element.contains(document.activeElement) ?? false)
    );
  }

  isEmpty(): boolean {
    if (this.intent !== null && this.intent.kind !== "launch") {
      return false;
    }
    return this.view?.isEmpty() ?? true;
  }

  cancelTurn(): boolean {
    return this.view?.cancelTurn() ?? false;
  }

  toggleVoiceInput(): void {
    if (this.menu === null) {
      this.view?.toggleVoiceInput();
    }
  }

  openModeMenu(): void {
    if (this.menu === null) {
      this.view?.openModeMenu();
    }
  }

  openModelMenu(): void {
    if (this.menu === null) {
      this.view?.openModelMenu();
    }
  }

  lastSession(): string | null {
    return this.service?.session?.session ?? null;
  }

  sessionId(): string | null {
    if (this.released) {
      return null;
    }
    const acknowledged = this.service?.session?.session;
    if (acknowledged !== undefined) {
      return acknowledged;
    }
    return this.intent?.kind === "resume" || this.intent?.kind === "pick"
      ? (this.intent.session ?? null)
      : null;
  }

  retry(): void {
    const service = this.service;
    if (service === null) {
      return;
    }
    const last = this.released ? this.lastSession() : null;
    if (last !== null) {
      const reopen: Intent = { kind: "resume", session: last };
      this.released = false;
      this.intent = reopen;
      if (this.opens(reopen, service)) {
        this.resumeHere(service, last);
      }
      return;
    }
    const intent = this.intent;
    if (service.session !== null || intent?.kind !== "pick" || intent.session === undefined) {
      return;
    }
    this.intent = { kind: "resume", session: intent.session };
    this.act(service, service.resumable);
  }

  closeConversation(): void {
    if (!this.released) {
      this.service?.closeSession();
    }
  }

  chats(): readonly ResumableConversation[] {
    return this.shown(this.service?.resumable ?? []);
  }

  listChats(): Promise<readonly ResumableConversation[]> {
    const service = this.service;
    if (service === null) {
      return Promise.resolve([]);
    }
    service.list();
    return new Promise((resolve) => {
      const answered = service.onDidChangeResumable((resumable) => {
        clearTimeout(waited);
        answered.dispose();
        resolve(this.shown(resumable));
      });
      const waited = setTimeout(() => {
        answered.dispose();
        resolve(this.shown(service.resumable));
      }, LIST_WAIT_MS);
    });
  }

  watchChats(listener: (chats: readonly ResumableConversation[]) => void): { dispose(): void } {
    const service = this.service;
    if (service === null) {
      return { dispose: () => undefined };
    }
    return service.onDidChangeResumable((resumable) => listener(this.shown(resumable)));
  }

  discardChat(session: string): boolean {
    const service = this.service;
    if (service === null || !service.discard(session)) {
      return false;
    }
    this.discarding.set(session, service.connection);
    return true;
  }

  isListed(session: string): boolean {
    return this.service?.resumable.some((listed) => listed.session === session) ?? false;
  }

  deleteConversation(): boolean {
    const session = this.released ? this.lastSession() : this.sessionId();
    if (
      session !== null &&
      session === this.deleting?.session &&
      this.deleting.connection === this.service?.connection
    ) {
      return true;
    }
    if (this.service === null || session === null || !this.service.discard(session)) {
      return false;
    }
    this.deleting = { session, connection: this.service.connection };
    this.discarding.set(session, this.service.connection);
    return true;
  }

  private shown(resumable: readonly ResumableConversation[]): readonly ResumableConversation[] {
    return resumable.filter((chat) => !this.discarding.has(chat.session));
  }

  private act(service: AgentSessionService, resumable: readonly ResumableConversation[]): void {
    const intent = this.intent;
    if (intent === null || (service.session !== null && !this.released)) {
      return;
    }
    switch (intent.kind) {
      case "pick":
        return;
      case "launch": {
        const target = defaultAgent(service.agents);
        if (target !== undefined && this.opens(intent, service)) {
          service.launch(target);
        }
        return;
      }
      case "resume": {
        if (!resumable.some((listed) => listed.session === intent.session)) {
          this.intent = { kind: "launch" };
          this.act(service, resumable);
          return;
        }
        if (this.opens(intent, service)) {
          this.resumeHere(service, intent.session);
        }
        return;
      }
    }
  }

  private opens(intent: Intent, service: AgentSessionService): boolean {
    if (this.opened?.intent === intent && this.opened.connection === service.connection) {
      return false;
    }
    this.opened = { intent, connection: service.connection };
    return true;
  }

  private refused(service: AgentSessionService, message: string): void {
    const intent = this.intent;
    if (intent?.kind === "launch" && this.released) {
      this.pick(service, message);
      return;
    }
    if (intent?.kind !== "resume" || service.session !== null) {
      return;
    }
    this.pick(service, message, intent.session);
  }

  private pick(service: AgentSessionService, message: string, session?: string): void {
    this.intent = { kind: "pick", session };
    if (this.menu !== null) {
      this.menu.fail(message);
      return;
    }
    const focused = this.view?.hasFocus() ?? false;
    const menu = this.showMenu(service);
    menu.fail(message);
    if (focused) {
      menu.focus();
    }
  }

  private deleted(service: AgentSessionService, resumable: readonly ResumableConversation[]): void {
    const session = this.deleting?.session ?? null;
    if (session === null || resumable.some((listed) => listed.session === session)) {
      return;
    }
    this.deleting = null;
    this.intent = null;
    this.released = true;
    service.forget();
    if (this.openChats.closeIfOthers(this)) {
      return;
    }
    this.intent = { kind: "launch" };
    this.act(service, resumable);
  }

  private showMenu(service: AgentSessionService): AgentMenu {
    const menu = this._register(new AgentMenu(this.menuDelegate(service)));
    this.menu = menu;
    if (this.view !== null) {
      this.view.element.hidden = true;
    }
    this.element.appendChild(menu.element);
    return menu;
  }

  private hideMenu(): void {
    const menu = this.menu;
    if (menu === null) {
      return;
    }
    const focused = menu.holdsFocus();
    menu.element.remove();
    menu.dispose();
    this.menu = null;
    if (this.view !== null) {
      this.view.element.hidden = false;
      if (focused) {
        this.view.focusInput();
      }
    }
  }

  private resumeHere(service: AgentSessionService, session: string): boolean {
    if (this.revealChat(session, this, false)) {
      return true;
    }
    return service.resume(session);
  }

  private menuDelegate(service: AgentSessionService): AgentMenuDelegate {
    return {
      get agents() {
        return service.agents;
      },
      onDidChangeAgents: service.onDidChangeAgents,
      onError: service.onError,
      get connection() {
        return service.connection;
      },
      launch: (agent) => service.launch(agent),
    };
  }
}
