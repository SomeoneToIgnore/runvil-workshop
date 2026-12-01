// The agent menu: the list of discovered agents an operator launches a
// session from, and under it the unfinished conversations an operator
// resumes, each named by its first message and its agent. The agent panel
// shows it when it is opened to resume one. It has no lead text: the empty
// state is the launcher's list alone, with nothing above the composer the
// session view puts at the bottom. Renders from the delegate's two lists,
// re-renders on every push of either (each is a complete snapshot per
// connect), and disables its buttons after a launch or a resume goes out -
// the session acknowledgment hides the whole menu, and an error frame (a
// refused launch or resume) re-enables it with the server's message shown.
// The one locally-authored message is for the failure the server can never
// report: the socket is down and the request never left.

import "./agent-session.css";

import type { Event } from "@workshop/platform/event";
import { Disposable } from "@workshop/platform/lifecycle";
import type { ResumableConversation } from "../../services/protocol";

/**
 * The slice of agent-session state the menu reads and dispatches
 * through; `AgentSessionService` satisfies it structurally.
 */
export interface AgentMenuDelegate {
  /** The discovered agent names, as last pushed by the server. */
  readonly agents: readonly string[];
  readonly onDidChangeAgents: Event<readonly string[]>;
  /** Fires with every error the session surface folded, message as shown. */
  readonly onError: Event<string>;
  /** Asks the server to launch the agent; false when the socket is down. */
  launch(agent: string): boolean;
  /** The resumable conversations, newest first, as last pushed by the server. */
  readonly resumable: readonly ResumableConversation[];
  readonly onDidChangeResumable: Event<readonly ResumableConversation[]>;
  /** Asks the server to resume the conversation; false when the socket is down. */
  resume(session: string): boolean;
}

/** The launchable-agent list, shown while the panel has no session. */
export class AgentMenu extends Disposable {
  readonly element: HTMLElement;
  private readonly list: HTMLUListElement;
  private readonly unfinished: HTMLUListElement;
  private readonly empty: HTMLParagraphElement;
  private readonly errorLine: HTMLParagraphElement;
  /** True from a sent launch until an error frame frees the menu. */
  private launching = false;

  constructor(private readonly delegate: AgentMenuDelegate) {
    super();
    this.element = document.createElement("section");
    this.element.className = "ws-agent-menu";
    this.element.setAttribute("aria-label", "Agents");

    this.list = document.createElement("ul");
    this.list.className = "ws-agent-menu__list";

    this.unfinished = document.createElement("ul");
    this.unfinished.className = "ws-agent-menu__list";
    this.unfinished.setAttribute("aria-label", "Unfinished conversations");

    this.empty = document.createElement("p");
    this.empty.className = "ws-agent-menu__empty";
    this.empty.textContent = "No agents discovered.";

    this.errorLine = document.createElement("p");
    this.errorLine.className = "ws-agent-menu__error";
    this.errorLine.hidden = true;

    this.element.append(this.list, this.unfinished, this.empty, this.errorLine);

    this._register(this.delegate.onDidChangeAgents(() => this.render()));
    this._register(this.delegate.onDidChangeResumable(() => this.render()));
    this._register(
      this.delegate.onError((message) => {
        // A refused launch answers with an error frame; the menu frees
        // itself for another try and shows the server's message.
        this.launching = false;
        this.errorLine.textContent = message;
        this.errorLine.hidden = false;
        this.render();
      }),
    );
    this.render();
  }

  private render(): void {
    const agents = this.delegate.agents;
    this.list.replaceChildren();
    for (const agent of agents) {
      const entry = document.createElement("li");
      const launch = document.createElement("button");
      launch.type = "button";
      launch.className = "ws-agent-menu__launch";
      launch.textContent = agent;
      launch.disabled = this.launching;
      launch.addEventListener("click", () => this.open(() => this.delegate.launch(agent)));
      entry.appendChild(launch);
      this.list.appendChild(entry);
    }
    this.unfinished.replaceChildren();
    for (const conversation of this.delegate.resumable) {
      const entry = document.createElement("li");
      const resume = document.createElement("button");
      resume.type = "button";
      resume.className = "ws-agent-menu__launch";
      resume.textContent = `${conversation.title} (${conversation.agent})`;
      resume.disabled = this.launching;
      resume.addEventListener("click", () =>
        this.open(() => this.delegate.resume(conversation.session)),
      );
      entry.appendChild(resume);
      this.unfinished.appendChild(entry);
    }
    this.unfinished.hidden = this.delegate.resumable.length === 0;
    this.list.hidden = agents.length === 0;
    this.empty.hidden = agents.length > 0;
  }

  private open(send: () => boolean): void {
    if (this.launching) {
      return;
    }
    this.errorLine.hidden = true;
    if (!send()) {
      this.errorLine.textContent =
        "The agent socket is down; it reconnects by itself. Try again shortly.";
      this.errorLine.hidden = false;
      return;
    }
    this.launching = true;
    this.render();
  }
}
