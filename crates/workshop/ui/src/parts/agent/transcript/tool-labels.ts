// Tool labels for the agent transcript: the verb and details a tool call
// shows, the loading rule, and the grammar of a group's summary. Pure and
// DOM-free; the transcript model composes these into rows, and the view
// only paints what they return. The tool id and the call arguments are
// untrusted model-era data, so every parse here degrades to "no details"
// rather than throwing.

import type { ToolCallRow } from "../../../services/agent-session";
import { baseName } from "../../../base/paths";

/** The families of tool the transcript words differently. */
export type ToolKind = "read" | "search" | "fetch" | "ask" | "other";

/** What a tool line reads: a verb, details after it, and the call name's span. */
export interface ToolLabel {
  /** The verb: "Searching web" while loading, "Searched web" once done. */
  readonly action: string;
  /** The text after the verb; "" when the call has none. */
  readonly details: string;
  /**
   * The call name when it leads `details` and renders in the verb's
   * color (a generic tool's `read in fs`), or null when `details` is
   * plain.
   */
  readonly callName: string | null;
}

/** Where a clicked `Read` line jumps in the editor. */
export interface ReadTarget {
  readonly path: string;
  /** 1-based starting line of the read. */
  readonly line: number;
}

/** How many calls of each family a group holds. */
export interface ToolCounts {
  readonly files: number;
  readonly searches: number;
  readonly fetches: number;
  readonly tools: number;
}

/** A group's header: the verb and the parts that follow it. */
export interface GroupSummary {
  readonly action: string;
  readonly details: string;
}

/** The turn a tool call sits in, as the loading rule reads it. */
export interface TurnState {
  /** True for the transcript's last turn. */
  readonly last: boolean;
  /** True while the service is generating. */
  readonly generating: boolean;
}

/**
 * The family of a vendor-qualified tool name (`vendor/tool`, such as
 * `runvil/web/search`). Only the fixed names of runvil's read, ask,
 * search, and fetch tools are special, so the same tool id from another
 * vendor's Pack is generic. A null name, a call without a vendor, is generic.
 */
export function toolKind(qualified: string | null): ToolKind {
  switch (qualified) {
    case "runvil/std/read":
      return "read";
    case "runvil/web/search":
      return "search";
    case "runvil/web/fetch":
      return "fetch";
    case "runvil/user-input/ask":
      return "ask";
    default:
      return "other";
  }
}

/** A call's vendor-qualified tool name, or null when the call names no vendor or no tool. */
export function qualifiedTool(call: ToolCallRow): string | null {
  return call.vendor === null || call.tool === null ? null : `${call.vendor}/${call.tool}`;
}

/**
 * Whether a call is loading. A call is loading while it has no result
 * and its turn is generating. An ask call is also loading while it waits
 * for the operator's answer, because `generating` is off during a wait;
 * that wait can only be in the last turn, so an ask left unanswered in an
 * earlier turn (a canceled wait) is not loading.
 */
export function isToolLoading(kind: ToolKind, hasResult: boolean, turn: TurnState): boolean {
  if (hasResult) {
    return false;
  }
  if (kind === "ask") {
    return turn.last;
  }
  return turn.last && turn.generating;
}

/** Parses a call's compact-JSON arguments as an object, or null on any other input. */
function parseArgs(args: string): Record<string, unknown> | null {
  if (args === "") {
    return null;
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(args);
  } catch {
    return null;
  }
  if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
    return null;
  }
  return parsed as Record<string, unknown>;
}

/** One string argument of a call's compact-JSON arguments, or "". */
function stringArg(args: string, key: string): string {
  const parsed = parseArgs(args);
  if (parsed === null) {
    return "";
  }
  const value = parsed[key];
  return typeof value === "string" ? value : "";
}

/** One finite integer argument of a call's compact-JSON arguments, or null. */
function intArg(args: string, key: string): number | null {
  const parsed = parseArgs(args);
  if (parsed === null) {
    return null;
  }
  const value = parsed[key];
  return typeof value === "number" && Number.isFinite(value) && Number.isInteger(value) ? value : null;
}

const TOP_OMITTED = /^\.\.\. (\d+) lines? not shown \.\.\.\n/;
const BOTTOM_OMITTED = /\n\.\.\. \d+ lines? not shown \.\.\.$/;
const NOTE_LINE = /\n\[Note: [^\n]+\]$/;
const EXCEEDS_PREFIX = "Requested content exceeds maximum allowed characters";

/** Whether a `Read` tool result is an error rather than file contents. */
export function isReadFailure(result: string): boolean {
  return result.startsWith("Error:") || result.startsWith("std_Read:");
}

/** Derives the 1-based inclusive `[first, last]` line range from a successful `Read` result. */
function readLineRange(result: string): readonly [number, number] {
  let body = result;
  let first = 1;
  const top = TOP_OMITTED.exec(body);
  if (top !== null) {
    first = Number(top[1]) + 1;
    body = body.slice(top[0].length);
  }
  while (NOTE_LINE.test(body)) {
    body = body.replace(NOTE_LINE, "");
  }
  body = body.replace(BOTTOM_OMITTED, "");
  const count = body.split("\n").length;
  return [first, first + count - 1];
}

/**
 * The file path and 1-based starting line a settled, successful `Read`
 * call opens in the editor when clicked, or null for failed/loading calls.
 */
export function readTarget(call: ToolCallRow, result: string | null): ReadTarget | null {
  if (toolKind(qualifiedTool(call)) !== "read" || result === null || isReadFailure(result)) {
    return null;
  }
  const path = stringArg(call.args, "path").trim();
  if (path === "") {
    return null;
  }
  if (result === "File is empty.") {
    return { path, line: 1 };
  }
  if (result.startsWith(EXCEEDS_PREFIX)) {
    const offset = intArg(call.args, "offset");
    return { path, line: offset !== null && offset > 0 ? offset : 1 };
  }
  const [first] = readLineRange(result);
  return { path, line: first };
}

function readLabel(call: ToolCallRow, loading: boolean, result: string | null): ToolLabel {
  const path = stringArg(call.args, "path").trim();
  const name = path === "" ? "" : baseName(path);
  if (loading) {
    return { action: "Reading", details: name, callName: null };
  }
  if (name === "" || (result !== null && isReadFailure(result))) {
    return { action: "Read", details: "attempted", callName: null };
  }
  if (result === null || result === "File is empty.") {
    return { action: "Read", details: name, callName: null };
  }
  if (result.startsWith(EXCEEDS_PREFIX)) {
    const offset = intArg(call.args, "offset");
    const limit = intArg(call.args, "limit");
    if (limit !== null && limit >= 1 && (offset === null || offset >= 0)) {
      const start = offset === null || offset === 0 ? 1 : offset;
      return { action: "Read", details: `${name} L${start}-${start + limit - 1}`, callName: null };
    }
    return { action: "Read", details: name, callName: null };
  }
  const [first, last] = readLineRange(result);
  return { action: "Read", details: `${name} L${first}-${last}`, callName: null };
}

/**
 * The verb and details of one tool call. runvil's `std/read` shows the
 * file's basename and `L<first>-<last>` range (or `attempted` on failure);
 * `web/search` and `web/fetch` read their query and url arguments; runvil's
 * ask tool has no details; any other tool reads `<call name> in <tool id namespace>`,
 * with the call name flagged for the verb's color.
 */
export function toolLabel(call: ToolCallRow, loading: boolean, result: string | null = null): ToolLabel {
  switch (toolKind(qualifiedTool(call))) {
    case "read":
      return readLabel(call, loading, result);
    case "search":
      return {
        action: loading ? "Searching web" : "Searched web",
        details: stringArg(call.args, "query"),
        callName: null,
      };
    case "fetch":
      return {
        action: loading ? "Fetching page" : "Fetched page",
        details: stringArg(call.args, "url"),
        callName: null,
      };
    case "ask":
      return {
        action: loading ? "Asking questions" : "Asked questions",
        details: "",
        callName: null,
      };
    case "other": {
      const action = loading ? "Running" : "Ran";
      if (call.name === "") {
        return { action, details: call.tool ?? "", callName: null };
      }
      const namespace = call.tool === null ? "" : call.tool.split("/")[0] ?? "";
      return {
        action,
        details: namespace === "" ? call.name : `${call.name} in ${namespace}`,
        callName: call.name,
      };
    }
  }
}

function plural(count: number, one: string, many: string): string {
  return `${count} ${count === 1 ? one : many}`;
}

/**
 * A group's header. The verb is Exploring while the group is the last row
 * of a generating turn and Explored otherwise. The parts come in a fixed
 * order - files, searches, fetches, other tools - and are joined with ", ":
 * there is no "and". A family with no calls is left out.
 */
export function groupSummary(counts: ToolCounts, active: boolean): GroupSummary {
  const parts: string[] = [];
  if (counts.files > 0) {
    parts.push(plural(counts.files, "file", "files"));
  }
  if (counts.searches > 0) {
    parts.push(plural(counts.searches, "search", "searches"));
  }
  if (counts.fetches > 0) {
    parts.push(plural(counts.fetches, "fetch", "fetches"));
  }
  if (counts.tools > 0) {
    parts.push(plural(counts.tools, "tool", "tools"));
  }
  return { action: active ? "Exploring" : "Explored", details: parts.join(", ") };
}
