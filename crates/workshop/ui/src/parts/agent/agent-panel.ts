// The agent-session surface as a Dockview panel: one socket, one
// session, one panel - the modal design. The panel composes the wire
// (AgentSocket), the state (AgentSessionService), and the session view.
// Closing the panel releases its hold on its conversation, which ends on
// the server once no other tab or client holds it and leaves the run open
// in its journal, then disposes the tree and closes its socket.
// Every new panel gets a fresh socket and therefore a fresh server
// session, unless its params open it to resume one: `resume: "pick"`
// shows the agent menu with the unfinished conversations in place of the
// session until one is chosen, `resume: "last"` resumes the newest, or
// launches as a new panel does when there is none, and `session` resumes
// that conversation when the server lists it, which is how a restored
// layout brings each tab's conversation back. Once a session is
// acknowledged, the params hold its id and no `resume`. A conversation
// that another tab already holds is revealed there, and the panel that
// would have opened it a second time closes. The panel is also the handle
// the agent commands act through (agent-handle.ts): focus the composer,
// stop the turn, open the mode and model menus, answer whether the chat
// is empty enough to reuse, and name the conversation it holds.

import type { GroupPanelPartInitParameters } from "dockview";
import { toDisposable } from "@workshop/platform/lifecycle";
import { WorkshopPart } from "@workshop/platform/workshop-part";
import { AgentSessionService } from "../../services/agent-session";
import { AgentSocket } from "../../services/agent-socket";
import type { ModelService } from "../../services/model-service";
import type { SpeechCaptureService } from "../../services/speech-capture";
import type { SttStatus } from "../../services/stt-status";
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

/** What a panel opened to resume a conversation does: pick one, or take the newest. */
export type AgentPanelResume = "pick" | "last";

/**
 * Reveals the tab other than the given panel that holds the conversation
 * with this id; false when no other tab holds it.
 */
export type RevealChat = (session: string, except: AgentPanelHandle) => boolean;

/** The reveal of a panel built without the dock (the registry tests): no other tab exists. */
const NO_OTHER_TAB: RevealChat = () => false;

/** The agent a new panel launches: the built-in chat, else the first one listed. */
function defaultAgent(agents: readonly string[]): string | undefined {
  return agents.includes("chat") ? "chat" : agents[0];
}

export class AgentPanel extends WorkshopPart implements AgentPanelHandle {
  private instance: string | undefined;
  private resume: AgentPanelResume | undefined;
  private restored: string | undefined;
  private service: AgentSessionService | null = null;
  private view: AgentSessionView | null = null;
  // A focus asked for before the view exists lands as soon as it does.
  private focusWhenBuilt = false;

  constructor(
    private readonly status: SttStatus = SILENT_STATUS,
    private readonly modelService?: ModelService,
    private readonly speechCapture?: SpeechCaptureService,
    private readonly revealChat: RevealChat = NO_OTHER_TAB,
  ) {
    super();
    this.element.className = "ws-agent-panel";
  }

  override init(parameters: GroupPanelPartInitParameters): void {
    const instance = parameters.params?.instance;
    this.instance = typeof instance === "string" ? instance : undefined;
    const resume = parameters.params?.resume;
    this.resume = resume === "pick" || resume === "last" ? resume : undefined;
    const session = parameters.params?.session;
    this.restored = typeof session === "string" ? session : undefined;
    super.init(parameters);
  }

  protected create(parent: HTMLElement): void {
    const socket = new AgentSocket();
    const service = new AgentSessionService(socket);
    this._register(toDisposable(() => service.closeSession()));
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
    const menu =
      this.resume === "pick" ? this._register(new AgentMenu(this.menuDelegate(service))) : null;
    if (menu !== null) {
      view.element.hidden = true;
      parent.appendChild(menu.element);
    }
    this._register(
      service.onDidChangeSession((frame) => {
        if (menu !== null) {
          menu.element.remove();
          view.element.hidden = false;
        }
        this.resume = undefined;
        this.restored = undefined;
        this.panelApi?.updateParameters({
          instance: this.instance,
          session: frame.session,
          resume: undefined,
        });
      }),
    );
    this._register(
      service.onDidChangeAgents((agents) => {
        const target = defaultAgent(agents);
        if (
          this.resume === undefined &&
          this.restored === undefined &&
          target !== undefined &&
          service.session === null
        ) {
          service.launch(target);
        }
      }),
    );
    this._register(
      service.onDidChangeResumable((resumable) => {
        if (service.session !== null) {
          return;
        }
        const target = defaultAgent(service.agents);
        if (this.restored !== undefined) {
          const restored = this.restored;
          if (resumable.some((conversation) => conversation.session === restored)) {
            service.resume(restored);
          } else if (target !== undefined) {
            this.restored = undefined;
            service.launch(target);
          }
          return;
        }
        if (this.resume !== "last") {
          return;
        }
        const newest = resumable[0];
        if (newest !== undefined) {
          this.resumeHere(service, newest.session);
        } else if (target !== undefined) {
          service.launch(target);
        }
      }),
    );
    socket.connect();
    if (this.focusWhenBuilt) {
      this.focusWhenBuilt = false;
      view.focusInput();
    }
  }

  focusInput(): void {
    if (this.view === null) {
      this.focusWhenBuilt = true;
      return;
    }
    this.view.focusInput();
  }

  hasFocus(): boolean {
    return this.view?.hasFocus() ?? false;
  }

  isEmpty(): boolean {
    return this.view?.isEmpty() ?? true;
  }

  cancelTurn(): boolean {
    return this.view?.cancelTurn() ?? false;
  }

  toggleVoiceInput(): void {
    this.view?.toggleVoiceInput();
  }

  openModeMenu(): void {
    this.view?.openModeMenu();
  }

  openModelMenu(): void {
    this.view?.openModelMenu();
  }

  sessionId(): string | null {
    return this.service?.session?.session ?? null;
  }

  /**
   * Resumes the conversation `session` in this panel, or, when another
   * tab holds it, reveals that tab and closes this one. False when the
   * socket is down and nothing was sent.
   */
  private resumeHere(service: AgentSessionService, session: string): boolean {
    if (this.revealChat(session, this)) {
      this.panelApi?.close();
      return true;
    }
    return service.resume(session);
  }

  /** The menu's view of `service`, whose resume goes through `resumeHere`. */
  private menuDelegate(service: AgentSessionService): AgentMenuDelegate {
    return {
      get agents() {
        return service.agents;
      },
      onDidChangeAgents: service.onDidChangeAgents,
      onError: service.onError,
      launch: (agent) => service.launch(agent),
      get resumable() {
        return service.resumable;
      },
      onDidChangeResumable: service.onDidChangeResumable,
      resume: (session) => this.resumeHere(service, session),
    };
  }
}
