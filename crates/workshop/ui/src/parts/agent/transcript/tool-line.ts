// A tool call as the transcript shows it: one line, "Read read.rs L1-122",
// "Ran read in fs", or "Searched web <query>", used both as a standalone
// tool row and as a step inside a group. The verb and details come from
// the model's tool label; the line adds the behavior.
//
// - A successful `Read` line opens the file in the editor at the starting
//   line when clicked. A failed `Read attempted` line expands into its
//   arguments and error text so everything remains inspectable.
// - Search and fetch lines are not expandable. They open a hover card
//   (web-hover-card.ts) listing the result titles and URLs, disabled
//   while the call is loading.
// - An ask line is plain text; it waits on the operator, not on a result.
// - Any other tool expands into one block - its arguments as indented
//   JSON, a blank line, then its result - when it has either.
//
// While the call is loading only the verb shimmers; there are no icons,
// dots, or badges. Arguments and results are untrusted tool data and land
// through textContent. Open state lives in the line's Collapsible, so it
// survives every `update`.

import "./tool-line.css";

import type { IDisposable } from "@workshop/platform/lifecycle";
import { Collapsible } from "./collapsible";
import { readTarget, type ReadTarget } from "./tool-labels";
import type { ToolStep } from "./transcript-model";
import { WebHoverCard, webCardEntries } from "./web-hover-card";

/** The arguments as indented JSON, the raw text when they don't parse, or "" for none. */
function prettyArguments(args: string): string {
  if (args === "") {
    return "";
  }
  try {
    return JSON.stringify(JSON.parse(args) as unknown, null, 2);
  } catch {
    return args;
  }
}

/** The generic block's text: the arguments, a blank line, then the result. */
export function toolBlockText(step: ToolStep): string {
  const parts: string[] = [];
  const args = prettyArguments(step.call.args);
  if (args !== "") {
    parts.push(args);
  }
  if (step.result !== null && step.result !== "") {
    parts.push(step.result);
  }
  return parts.join("\n\n");
}

/** One tool line. */
export class ToolLine implements IDisposable {
  readonly kind = "tool";
  readonly element: HTMLElement;

  private readonly collapsible: Collapsible;
  private readonly pre: HTMLPreElement;
  private readonly card: WebHoverCard;
  private readonly onOpenFile: ((path: string, line: number) => void) | undefined;
  private target: ReadTarget | null = null;
  private text = "";
  private label = "";

  private readonly onHeaderClick = (): void => {
    if (this.target !== null) {
      this.onOpenFile?.(this.target.path, this.target.line);
    }
  };

  private readonly onHeaderKeydown = (event: KeyboardEvent): void => {
    if (this.target !== null && (event.key === "Enter" || event.key === " ")) {
      event.preventDefault();
      this.onOpenFile?.(this.target.path, this.target.line);
    }
  };

  constructor(onOpenFile?: (path: string, line: number) => void) {
    this.onOpenFile = onOpenFile;
    this.collapsible = new Collapsible();
    this.element = this.collapsible.element;
    this.element.classList.add("ws-tool-line");

    const block = document.createElement("div");
    block.className = "ws-tool-block";
    this.pre = document.createElement("pre");
    this.pre.className = "ws-tool-block__pre";
    block.appendChild(this.pre);
    this.collapsible.body.appendChild(block);

    this.collapsible.header.addEventListener("click", this.onHeaderClick);
    this.collapsible.header.addEventListener("keydown", this.onHeaderKeydown);

    // The card hangs off the header line, not the whole element, so an
    // opened block never keeps it alive.
    this.card = new WebHoverCard(this.collapsible.header);
  }

  /** Paints the step, leaving the open state and the card's timers alone. */
  update(step: ToolStep): void {
    this.collapsible.setHeader({
      action: step.label.action,
      details: step.label.details,
      callName: step.label.callName,
      shimmer: step.loading ? "tool" : null,
    });
    this.element.dataset["toolKind"] = step.toolKind;
    this.element.dataset["loading"] = String(step.loading);
    this.label = `${step.label.action} ${step.label.details}`.trim();

    if (step.toolKind === "read") {
      const target = step.loading ? null : readTarget(step.call, step.result);
      this.target = target;
      this.card.setEntries(null);
      if (target !== null) {
        this.text = "";
        this.pre.textContent = "";
        this.collapsible.setExpandable(false);
        this.setClickable(true);
        return;
      }
      this.setClickable(false);
      if (!step.loading && step.result !== null) {
        const text = toolBlockText(step);
        if (text !== this.text) {
          this.text = text;
          this.pre.textContent = text;
        }
        this.collapsible.setExpandable(text !== "");
        return;
      }
      this.text = "";
      this.pre.textContent = "";
      this.collapsible.setExpandable(false);
      return;
    }

    this.target = null;
    this.setClickable(false);

    if (step.toolKind === "other") {
      const text = toolBlockText(step);
      if (text !== this.text) {
        this.text = text;
        this.pre.textContent = text;
      }
      this.collapsible.setExpandable(text !== "");
      this.card.setEntries(null);
      return;
    }

    this.text = "";
    this.pre.textContent = "";
    this.collapsible.setExpandable(false);
    if (step.toolKind === "search" || step.toolKind === "fetch") {
      this.card.setEntries(webCardEntries(step.toolKind, step.call.args, step.result));
      this.card.setDisabled(step.loading);
    } else {
      this.card.setEntries(null);
    }
  }

  private setClickable(clickable: boolean): void {
    this.element.dataset["clickable"] = String(clickable);
    if (clickable) {
      this.collapsible.header.setAttribute("role", "button");
      this.collapsible.header.tabIndex = 0;
    }
  }

  /** The operator's own open or closed choice for the block, or null while they've made none. */
  get operatorChoice(): boolean | null {
    return this.collapsible.operatorChoice;
  }

  /** Takes over the operator's choice from the line this one replaces. */
  adoptChoice(choice: boolean | null): void {
    this.collapsible.adoptChoice(choice);
  }

  /** The line's visible text, for the transcript's Copy Message. */
  copyText(): string {
    return this.label;
  }

  dispose(): void {
    this.collapsible.header.removeEventListener("click", this.onHeaderClick);
    this.collapsible.header.removeEventListener("keydown", this.onHeaderKeydown);
    this.card.dispose();
  }
}
