// The agent-session socket: one WebSocket to /agents/ws serving the agent
// list and one agent session at a time: the last chat tab's own delete
// starts the next session on the same socket, and a renewed resume starts
// a new life of the session it held. The frame shapes live in
// protocol.ts; the Rust half of the routing is
// crates/workshop/server/src/agents/socket.rs.
//
// Routing follows the SPA's delivery discipline, one class per frame:
//
// - The `agents` list is an ephemeral complete snapshot, resent by the
//   server on every connect, after each delete, on a `list` request, when
//   a chat takes its first message, and when a run ends: the newest push
//   supersedes every older one.
// - `agent_session` is the durable direct reply to a launch, attach, or
//   resume; the acknowledged session id is retained here so a reconnect
//   reattaches with `resume`.
// - `agent_event` frames are durable: the server drains them in log order,
//   and an attach replays the log from index zero, so this socket keeps a
//   per-session cursor and drops already-delivered indices - the client
//   half of the durable cursor-and-replay promise, which is also how a
//   reattach's replay stays duplicate-free for consumers.
// - `agent_delta` frames are ephemeral: they may drop under lag and are
//   never buffered here; each names the `reply` id of the durable event
//   that will supersede it, so the renderer coalesces chunks by that id
//   and the completed-reply event is the repair path.
//
// When the agent waits for the operator is a durable `agent_event` of kind
// `awaiting_input`, so it rides the event cursor like every other entry.
//
// This socket skips the boot queue: WorkshopSocket's queue guards the app-boot
// race where the server's first pushes beat handler wiring, but this
// socket is constructed and subscribed by its owning view before
// `connect()` is called, so no push can precede its handlers.

import { Emitter, type Event } from "@workshop/platform/event";
import { Disposable, toDisposable } from "@workshop/platform/lifecycle";
import {
  AGENT_FRAME_GUARDS,
  type AgentCancelFrame,
  type AgentCloseFrame,
  type AgentDeltaFrame,
  type AgentEventFrame,
  type AgentSessionFrame,
  type AttachFrame,
  type DiscardFrame,
  type InputResponseFrame,
  type LaunchFrame,
  type ListFrame,
  type ResumableConversation,
  type ResumeFrame,
  narrowFrame,
} from "./protocol";
import { ReconnectBackoff } from "@workshop/platform/reconnect-backoff";

function defaultUrl(): string {
  return `${location.protocol === "https:" ? "wss" : "ws"}://${location.host}/agents/ws`;
}

/**
 * The client of one /agents/ws socket. Sessions outlive sockets: after a
 * dropout the socket reconnects with backoff and, when an acknowledged
 * session has not ended, reattaches to it with `resume`, which attaches
 * to the running conversation or reopens it from its journal - the server
 * replays the event log from index zero, deduplicated here by the event
 * cursor. A reattach the server refuses surfaces as `onReattachRefused`
 * with the server's message, and a send or a cancel made before the
 * reattach's `resume` is answered reports false.
 */
export class AgentSocket extends Disposable {
  private socket: WebSocket | null = null;
  private readonly backoff = new ReconnectBackoff();
  /** The acknowledged session, retained so a reconnect reattaches. */
  private acknowledged: AgentSessionFrame | null = null;
  /** The next event-log index to deliver; everything below it already was. */
  private nextIndex = 0;

  private readonly _onAgents = this._register(new Emitter<string[]>());
  /** Fires for every pushed agent list - a complete snapshot per push. */
  readonly onAgents: Event<string[]> = this._onAgents.event;

  private readonly _onResumable = this._register(new Emitter<ResumableConversation[]>());
  /**
   * Fires for every pushed list of resumable conversations, right after
   * `onAgents` for the same push.
   */
  readonly onResumable: Event<ResumableConversation[]> = this._onResumable.event;

  private readonly _onSession = this._register(new Emitter<AgentSessionFrame>());
  /**
   * Fires for every session acknowledgment, including the one a reconnect's
   * reattach earns.
   */
  readonly onSession: Event<AgentSessionFrame> = this._onSession.event;

  private readonly _onEvent = this._register(new Emitter<AgentEventFrame>());
  /** Fires once per event-log entry, in log order, replay-deduplicated. */
  readonly onEvent: Event<AgentEventFrame> = this._onEvent.event;

  private readonly _onDelta = this._register(new Emitter<AgentDeltaFrame>());
  /**
   * Fires for every live streaming chunk. Ephemeral: chunks may drop under
   * lag; coalesce them by their `reply` id and replace them with the
   * superseding durable event when it arrives on `onEvent`.
   */
  readonly onDelta: Event<AgentDeltaFrame> = this._onDelta.event;

  private readonly _onError = this._register(new Emitter<string>());
  /** Fires for every server error frame but the one that refuses a reattach's `resume`, message as sent. */
  readonly onError: Event<string> = this._onError.event;

  private readonly _onDiscarded = this._register(new Emitter<string>());
  readonly onDiscarded: Event<string> = this._onDiscarded.event;

  private readonly _onDiscardRefused = this._register(
    new Emitter<{ readonly session: string; readonly message: string; readonly released: boolean }>(),
  );
  readonly onDiscardRefused: Event<{ readonly session: string; readonly message: string; readonly released: boolean }> =
    this._onDiscardRefused.event;

  private connections = 0;

  private reattachPending = false;

  private ended = false;

  private readonly _onReattachRefused = this._register(new Emitter<string>());
  /**
   * Fires with the server's message when it refuses a reattach's `resume`
   * or sends `session_ended` for the acknowledged session, and for nothing
   * else.
   */
  readonly onReattachRefused: Event<string> = this._onReattachRefused.event;

  private readonly _onDisconnect = this._register(new Emitter<void>());
  /** Fires when the socket disconnects; a reconnect is already scheduled. */
  readonly onDisconnect: Event<void> = this._onDisconnect.event;

  constructor(private readonly url: string = defaultUrl()) {
    super();
    // Disposal silences the socket before closing it (onclose detached
    // first), so teardown is never mistaken for a dropout: no disconnect
    // fan-out, no reconnect backoff.
    this._register(
      toDisposable(() => {
        this.backoff.cancel();
        const socket = this.socket;
        if (socket) {
          socket.onclose = null;
          socket.close();
          this.socket = null;
        }
      }),
    );
  }

  /** Opens the socket unless it is already open or opening. */
  connect(): void {
    if (this.socket) {
      return;
    }
    const socket = new WebSocket(this.url);
    this.socket = socket;
    socket.onopen = () => {
      this.connections += 1;
      this.backoff.reset();
      // Sessions outlive sockets: a fresh connection reattaches to the
      // acknowledged session unless its run ended, a refusal or
      // `session_ended` released it, or `forget` ended it. The replay from
      // index zero that follows is deduplicated by the event cursor.
      this.reattachPending = false;
      if (this.acknowledged && !this.ended) {
        this.reattachPending = true;
        this.sendFrame({
          type: "resume",
          session: this.acknowledged.session,
        } satisfies ResumeFrame);
      }
    };
    socket.onerror = () => {
      if (this.socket === socket) this.socket = null;
    };
    socket.onmessage = (event: MessageEvent) => this.route(event);
    socket.onclose = () => {
      if (this.socket === socket) this.socket = null;
      this._onDisconnect.fire(undefined);
      this.scheduleReconnect();
    };
  }

  /**
   * Sends one `launch` frame starting a session of the named agent. False
   * when the socket is down, nothing sent; the server answers with an
   * `agent_session` acknowledgment, or an error frame for an unknown name.
   */
  launch(agent: string): boolean {
    return this.sendFrame({ type: "launch", agent } satisfies LaunchFrame);
  }

  /**
   * Sends one `attach` frame joining the running session with this id.
   * The failure contract matches `launch`: false when the socket is down.
   * A reconnect reattaches with `resume` instead; only the tests call this.
   */
  attach(session: string): boolean {
    return this.sendFrame({ type: "attach", session } satisfies AttachFrame);
  }

  /**
   * Sends one `resume` frame reopening the listed conversation with this
   * id. The failure contract matches `launch`: false when the socket is
   * down; a resume of the acknowledged session after it ended clears that
   * end and starts the cursor over, so the next connection sends it again,
   * and it is answered as a reattach.
   */
  resume(session: string): boolean {
    const sent = this.sendFrame({ type: "resume", session } satisfies ResumeFrame);
    if (!sent) {
      return false;
    }
    if (this.ended && this.acknowledged?.session === session) {
      this.ended = false;
      this.nextIndex = 0;
      this.reattachPending = true;
    }
    return true;
  }

  /**
   * Sends the operator's message; false when the socket is not open or a
   * reattach's `resume` waits for its answer. The text goes byte-exact, at
   * any time: it answers the waiting agent or steers its running turn.
   */
  respond(text: string): boolean {
    return (
      !this.reattachPending &&
      this.sendFrame({ type: "input_response", text } satisfies InputResponseFrame)
    );
  }

  /**
   * Fires the session's turn-cancel. The server answers with nothing -
   * cancellation is a stop reason, not an error - so the caller settles
   * its own view. False when the socket is down or a reattach's `resume`
   * waits for its answer.
   */
  cancelTurn(): boolean {
    return !this.reattachPending && this.sendFrame({ type: "cancel" } satisfies AgentCancelFrame);
  }

  /**
   * Releases this socket's hold on the attached conversation, which ends
   * in the server's process once no socket holds it; its run stays
   * resumable from its journal. False when the socket is down.
   */
  closeSession(): boolean {
    return this.sendFrame({ type: "close" } satisfies AgentCloseFrame);
  }

  discard(session: string): boolean {
    return this.sendFrame({ type: "discard", session } satisfies DiscardFrame);
  }

  list(): boolean {
    return this.sendFrame({ type: "list" } satisfies ListFrame);
  }

  /**
   * Ends the acknowledged session for this socket: a reconnect no longer
   * reattaches to it, and the refusal of a reattach already sent is
   * dropped.
   */
  forget(): void {
    this.ended = true;
  }

  get connection(): number {
    return this.connections;
  }

  get reattaching(): boolean {
    return this.reattachPending;
  }

  /** Sends one JSON frame; false when the socket is down or the send threw. */
  private sendFrame(frame: Record<string, unknown>): boolean {
    const socket = this.socket;
    if (!socket || socket.readyState !== WebSocket.OPEN) {
      return false;
    }
    try {
      socket.send(JSON.stringify(frame));
      return true;
    } catch {
      // A send that throws mid-close is the same failure as a closed
      // socket; the close handler runs the cleanup.
      return false;
    }
  }

  /** Schedules the next reconnect attempt with exponential backoff. */
  private scheduleReconnect(): void {
    this.backoff.schedule(() => this.connect());
  }

  private route(event: MessageEvent): void {
    let parsed: unknown;
    try {
      parsed = JSON.parse(String(event.data));
    } catch {
      // A non-JSON frame is ignored; keep reading.
      return;
    }
    const frame = narrowFrame(AGENT_FRAME_GUARDS, parsed, "/agents/ws");
    switch (frame?.type) {
      case "agents":
        this._onAgents.fire(frame.agents);
        this._onResumable.fire(frame.resumable);
        return;
      case "agent_session":
        // A different session's log starts over at index zero, so the cursor
        // resets with it - otherwise a launch after a refused reattach (the
        // session died while disconnected) would silently swallow the new
        // log's head. A reattach to the same session keeps the cursor: that
        // dedup is the replay contract; a resume of a session that ended
        // starts the cursor over in `resume`, so its replay rebuilds the
        // transcript.
        if (this.acknowledged !== null && this.acknowledged.session !== frame.session) {
          this.nextIndex = 0;
        }
        this.ended = false;
        this.reattachPending = false;
        this.acknowledged = frame;
        this._onSession.fire(frame);
        return;
      case "agent_event":
        // The durable cursor: an attach replays the log from index zero, so
        // everything below the cursor was already delivered and drops here.
        if (frame.index < this.nextIndex) {
          return;
        }
        this.nextIndex = frame.index + 1;
        if (frame.event.kind === "run_ended") {
          this.ended = true;
        }
        this._onEvent.fire(frame);
        return;
      case "agent_delta":
        this._onDelta.fire(frame);
        return;
      case "error":
        if (this.reattachPending) {
          this.reattachPending = false;
          if (!this.ended) {
            this.ended = true;
            this._onReattachRefused.fire(frame.message);
          }
          return;
        }
        this._onError.fire(frame.message !== "" ? frame.message : "the agent session failed");
        return;
      case "session_ended":
        if (frame.session === this.acknowledged?.session) {
          this.reattachPending = false;
          this.ended = true;
          this._onReattachRefused.fire(frame.message);
        }
        return;
      case "discarded":
        this._onDiscarded.fire(frame.session);
        return;
      case "discard_refused":
        if (frame.released && frame.session === this.acknowledged?.session) {
          this.ended = true;
        }
        this._onDiscardRefused.fire({
          session: frame.session,
          message: frame.message,
          released: frame.released,
        });
        return;
    }
  }
}
