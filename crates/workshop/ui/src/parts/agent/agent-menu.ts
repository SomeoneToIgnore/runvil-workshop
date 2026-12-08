// The agent menu: the list of discovered agents an operator launches a
// session from. It has no lead text: the empty state is the launcher's list
// alone, with nothing above the composer the session view puts at the
// bottom. Renders from the delegate's agent list, re-renders when a push
// changes the agents it shows or frees the buttons a lost launch disabled,
// and disables its buttons after a launch goes out - the session
// acknowledgment hides the whole menu, and an error frame (a refused
// launch) re-enables it with the server's message shown; the agent list of
// a later connection re-enables it too, since a launch a socket drop lost
// gets no answer. The panel shows a refused resume, reconnect, or delete
// on the error line when it shows the menu, which frees it too. The one
// locally-authored message is for the failure the server can never
// report: the socket is down and the launch never left.

import "./agent-session.css";

import type { Event } from "@workshop/platform/event";
import { Disposable } from "@workshop/platform/lifecycle";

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
  /** The count of connections the socket has opened, so the menu knows a later one. */
  readonly connection: number;
  /** Asks the server to launch the agent; false when the socket is down. */
  launch(agent: string): boolean;
}

/** The launchable-agent list, shown while the panel has no session. */
export class AgentMenu extends Disposable {
  readonly element: HTMLElement;
  private readonly list: HTMLUListElement;
  private readonly empty: HTMLParagraphElement;
  private readonly errorLine: HTMLParagraphElement;
  /**
   * True from a sent launch until an error frame, a refused resume,
   * reconnect, or delete the panel shows, or a later connection's agent
   * list frees the menu.
   */
  private launching = false;
  private manualLaunch = false;
  private launchedOn = 0;
  private launched: string | null = null;
  private shown: readonly string[] = [];

  constructor(private readonly delegate: AgentMenuDelegate) {
    super();
    this.element = document.createElement("section");
    this.element.className = "ws-agent-menu";
    this.element.setAttribute("aria-label", "Agents");
    this.element.tabIndex = -1;

    this.list = document.createElement("ul");
    this.list.className = "ws-agent-menu__list";

    this.empty = document.createElement("p");
    this.empty.className = "ws-agent-menu__empty";
    this.empty.textContent = "No agents discovered.";

    this.errorLine = document.createElement("p");
    this.errorLine.className = "ws-agent-menu__error";
    this.errorLine.setAttribute("role", "alert");
    this.errorLine.hidden = true;

    this.element.append(this.list, this.empty, this.errorLine);

    this._register(
      this.delegate.onDidChangeAgents((agents) => {
        const freed = this.launching && this.delegate.connection !== this.launchedOn;
        if (freed) {
          this.launching = false;
          this.manualLaunch = false;
        }
        const same =
          agents.length === this.shown.length &&
          agents.every((agent, index) => agent === this.shown[index]);
        if (freed || !same) {
          this.render();
        }
      }),
    );
    // A refused launch answers with an error frame; the menu frees
    // itself for another try and shows the server's message.
    this._register(this.delegate.onError((message) => this.fail(message)));
    this.render();
  }

  focus(): void {
    (this.list.querySelector<HTMLButtonElement>("button:not(:disabled)") ?? this.element).focus();
  }

  holdsFocus(): boolean {
    return this.element.contains(document.activeElement);
  }

  get isLaunchingAgent(): boolean {
    return this.manualLaunch;
  }

  fail(message: string): void {
    this.launching = false;
    this.manualLaunch = false;
    this.errorLine.textContent = message;
    this.errorLine.hidden = false;
    this.render();
  }

  busy(): void {
    this.errorLine.hidden = true;
    this.launching = true;
    this.manualLaunch = false;
    this.launchedOn = this.delegate.connection;
    this.render();
  }

  private render(): void {
    const agents = this.delegate.agents;
    this.shown = agents;
    const active = document.activeElement;
    const focused = this.element.contains(active);
    const held = this.list.contains(active) ? active?.textContent : this.launched;
    if (focused) {
      this.element.focus();
    }
    this.list.replaceChildren();
    for (const agent of agents) {
      const entry = document.createElement("li");
      const launch = document.createElement("button");
      launch.type = "button";
      launch.className = "ws-agent-menu__launch";
      launch.textContent = agent;
      launch.disabled = this.launching;
      launch.addEventListener("click", () => this.launch(agent));
      entry.appendChild(launch);
      this.list.appendChild(entry);
    }
    this.list.hidden = agents.length === 0;
    this.empty.hidden = agents.length > 0;
    if (focused) {
      const same = [...this.list.querySelectorAll<HTMLButtonElement>("button")].find(
        (launch) => launch.textContent === held && !launch.disabled,
      );
      if (same === undefined) {
        this.focus();
      } else {
        same.focus();
      }
    }
  }

  private launch(agent: string): void {
    if (this.launching) {
      return;
    }
    this.launched = agent;
    this.errorLine.hidden = true;
    if (!this.delegate.launch(agent)) {
      this.errorLine.textContent =
        "The agent socket is down; it reconnects by itself. Try again shortly.";
      this.errorLine.hidden = false;
      return;
    }
    this.launching = true;
    this.manualLaunch = true;
    this.launchedOn = this.delegate.connection;
    this.render();
  }
}
