import { useRef, useEffect, useState, useCallback } from "react";

import logger from "./logger.tsx";

type Callback<T> = (msg: T) => void;

/** The largest message the backend accepts (`MAX_MESSAGE_SIZE` in server.rs), less room for
 * the request id that `requestReply` adds. */
export const MAX_MESSAGE_BYTES = (64 << 20) - 1024;

/** Whether `msg` is too large for the backend, which drops the connection over one that is. */
/** How long a page must have been hidden for its connection to be checked on its return. */
const PROBE_AFTER_HIDDEN_MS = 2000;
/** How long a connection checked on the page's return has to answer. */
const PROBE_TIMEOUT_MS = 3000;

export const isTooLarge = (msg: unknown) =>
  new Blob([JSON.stringify(msg)]).size > MAX_MESSAGE_BYTES;

interface BaseMessage {
  [key: string]: unknown;
}

export function useWebSocket<TMsgI, TMsgO extends BaseMessage>(
  url: string,
  /** The subprotocols to offer, read on every (re)connect. */
  protocols: () => string[] | undefined,
  onMessage: (msg: TMsgI | TMsgI[]) => void,
  onError: (err: Event) => void,
  onClose: (ev: CloseEvent) => void,
  /** Called when a connection is ready: on its first message. */
  onOpen?: () => void,
  /** Called with a message dropped while a lost connection is down (see `lost`). */
  onDropped?: (msg: TMsgO) => void,
) {
  const ws = useRef<WebSocket>(null);
  const queue = useRef<TMsgO[]>([]);
  const heartbeatInterval = useRef<number>(null);
  const [isReady, setIsReady] = useState<boolean>(false);
  // Ready once the server's first message arrives, not on open: a backend that rejects a
  // pairing code or token upgrades only to close straight away, sending nothing.
  const ready = useRef(false);
  // Set from losing a ready connection until the next one is ready. Messages sent meanwhile are
  // dropped rather than queued: the next connection's session has yet to select a repo and
  // collection, which happens in reply to its first messages, so it couldn't handle them.
  const lost = useRef(false);
  const onDroppedRef = useRef(onDropped);
  useEffect(() => {
    onDroppedRef.current = onDropped;
  });
  const callbacks = useRef<Map<number, Callback<TMsgI | { type: string }>>>(
    new Map(),
  );
  const idRef = useRef<number>(0);
  // Connects now rather than after the retry delay, e.g. once the protocols to offer change.
  const reconnectNow = useRef<() => void>(() => {});

  useEffect(() => {
    let isUnmounted = false;
    let retry: ReturnType<typeof setTimeout> | undefined;
    let retryNow = false;
    // When a dropped connection was last retried at once, so that one dropping again and again
    // is retried at the usual pace.
    let lastQuickRetry = 0;
    // Gives up on the current socket as if it had closed, reconnecting unless `reconnect` is false.
    let dropCurrent: ((reconnect: boolean) => void) | undefined;
    // A heartbeat sent to a socket that may have died unnoticed, and when the page was hidden.
    let probe: ReturnType<typeof setTimeout> | undefined;
    let hiddenAt: number | undefined;
    reconnectNow.current = () => {
      if (isUnmounted) return;
      if (retry !== undefined) {
        clearTimeout(retry);
        connect();
      } else {
        // The current attempt is still under way: retry as soon as it fails.
        retryNow = true;
      }
    };

    function connect() {
      retry = undefined;
      retryNow = false;
      const socket = new WebSocket(url, protocols());
      ws.current = socket;
      ready.current = false;
      // Whether this socket ever became ready, which `ready` stops telling once an error event
      // (which comes before the close) has cleared it.
      let wasReady = false;
      // Events of a socket given up on (`dropCurrent`) or replaced change nothing: its late
      // close would otherwise mark the connection that replaced it as lost.
      const isCurrent = () => ws.current === socket && !isUnmounted;

      socket.onopen = () => {
        if (!isCurrent()) return;
        logger.info("WebSocket connected");

        heartbeatInterval.current = setInterval(() => {
          if (ws.current && ws.current.readyState === WebSocket.OPEN) {
            ws.current.send(
              JSON.stringify({ type: "heartbeat", timestamp: Date.now() }),
            );
          }
        }, 10000);
      };

      // A throwing reply callback must not stop the rest of the batch from being handled.
      // A reply marked `partial` (progress) is one of several: the callback stays registered
      // for the replies after it, until one without the mark.
      const resolveCallback = (msg: { id?: unknown; partial?: unknown }) => {
        if (typeof msg.id !== "number") return;
        const cb = callbacks.current.get(msg.id);
        if (msg.partial !== true) callbacks.current.delete(msg.id);
        try {
          cb?.(msg as TMsgI);
        } catch (err) {
          logger.error(`Reply callback for request ${msg.id} failed`, err);
        }
      };

      socket.onmessage = (event) => {
        if (!isCurrent()) return;
        clearTimeout(probe);
        probe = undefined;
        let data;
        try {
          logger.debug(`Received WS message: ${event.data}`);
          data = JSON.parse(event.data);
        } catch {
          logger.warn(`Failed to parse WS message to JSON: ${event.data}`);
          return;
        }
        if (!ready.current) {
          ready.current = true;
          wasReady = true;
          lost.current = false;
          setIsReady(true);
          onOpen?.();
        }
        if (Array.isArray(data)) {
          data.forEach(resolveCallback);
        } else {
          resolveCallback(data);
        }
        onMessage(data);
      };

      socket.onerror = (err: Event) => {
        if (!isCurrent()) return;
        logger.error("WebSocket error", err);
        callbacks.current.forEach((cb) => cb({ type: "websocket-error" }));
        callbacks.current.clear();
        ready.current = false;
        setIsReady(false);
        onError(err);
      };

      const closed = (event: CloseEvent, reconnect: boolean) => {
        logger.info("WebSocket closed: ", event);
        clearTimeout(probe);
        probe = undefined;
        // Each connection starts its own heartbeat on open.
        if (heartbeatInterval.current) {
          clearInterval(heartbeatInterval.current);
          heartbeatInterval.current = null;
        }
        callbacks.current.forEach((cb) => cb({ type: "websocket-closed" }));
        callbacks.current.clear();
        // Sent while this connection was ready but already dead, e.g. by a page woken from a
        // locked screen before it noticed (their replies have just been failed): see `lost`.
        if (wasReady) {
          queue.current.splice(0).forEach((msg) => onDroppedRef.current?.(msg));
          lost.current = true;
        }
        ready.current = false;
        setIsReady(false);
        onClose(event);
        if (reconnect) {
          logger.info("Attempting to reconnect WebSocket...");
          // A ready connection that drops (e.g. while the screen was locked) is retried at once,
          // before the page shows it as lost; a failed attempt after a pause.
          const quick = wasReady && Date.now() - lastQuickRetry > 3000;
          if (quick) lastQuickRetry = Date.now();
          retry = setTimeout(() => connect(), retryNow || quick ? 0 : 3000);
        }
      };

      socket.onclose = (event: CloseEvent) => {
        if (!isCurrent()) return;
        closed(event, true);
      };

      dropCurrent = (reconnect) => {
        if (ws.current !== socket) return;
        socket.onopen =
          socket.onmessage =
          socket.onerror =
          socket.onclose =
            null;
        ws.current = null;
        socket.close();
        closed(new CloseEvent("close", { code: 1006 }), reconnect);
      };
    }

    // if we connect immediately, the first attempt fails (for the dev server)
    retry = setTimeout(() => connect(), 500);

    // A page coming back (an unlocked phone, a restored tab, a network that returns) retries
    // a lost connection now rather than at the next attempt. One that still looks open may have
    // died while the page slept without the browser noticing yet: it must answer a heartbeat.
    const onResume = (event: Event) => {
      if (document.visibilityState !== "visible") {
        hiddenAt ??= Date.now();
        return;
      }
      const wasAway =
        event.type === "online" ||
        (hiddenAt !== undefined &&
          Date.now() - hiddenAt > PROBE_AFTER_HIDDEN_MS);
      hiddenAt = undefined;
      if (!ready.current) {
        reconnectNow.current();
      } else if (ws.current?.readyState !== WebSocket.OPEN) {
        dropCurrent?.(true);
      } else if (wasAway && probe === undefined) {
        ws.current.send(
          JSON.stringify({ type: "heartbeat", timestamp: Date.now() }),
        );
        probe = setTimeout(() => {
          probe = undefined;
          logger.info("No answer from the WebSocket after resuming");
          dropCurrent?.(true);
        }, PROBE_TIMEOUT_MS);
      }
    };
    document.addEventListener("visibilitychange", onResume);
    window.addEventListener("pageshow", onResume);
    window.addEventListener("online", onResume);

    return () => {
      isUnmounted = true;
      clearTimeout(retry);
      clearTimeout(probe);
      document.removeEventListener("visibilitychange", onResume);
      window.removeEventListener("pageshow", onResume);
      window.removeEventListener("online", onResume);
      if (heartbeatInterval.current) {
        clearInterval(heartbeatInterval.current);
      }
      // Closed now rather than by its close event, which may come after the next connection's
      // first message (or never, from a socket that died unnoticed).
      logger.info("closing WebSocket");
      dropCurrent?.(false);
    };
  }, [url, protocols, onClose, onError, onMessage, onOpen]);

  useEffect(() => {
    if (ready.current && ws.current?.readyState === WebSocket.OPEN) {
      while (queue.current.length > 0) {
        const msg = queue.current.shift();
        ws.current.send(JSON.stringify(msg));
      }
    }
  }, [isReady]);

  /** Sends `o`, or queues it until the first connection is ready. Returns false if it was
   * dropped, as it is while a lost connection is down (see `lost`). */
  const sendMsg = useCallback((o: TMsgO) => {
    if (lost.current) {
      logger.debug(`Dropped WS message while reconnecting: ${o.type}`);
      onDroppedRef.current?.(o);
      return false;
    }
    queue.current.push(o);
    if (ready.current && ws.current?.readyState === WebSocket.OPEN) {
      while (queue.current.length > 0) {
        const msg = queue.current.shift();
        if (msg) {
          ws.current.send(JSON.stringify(msg));
        }
      }
    }
    return true;
  }, []);

  const requestReply = useCallback(
    (
      request: TMsgO,
      cb: (response: TMsgI | { type: string }) => void,
      timeout?: number,
    ) => {
      const id = ++idRef.current;
      const msgWithId = { ...request, id };
      callbacks.current.set(id, cb);

      if (timeout) {
        setTimeout(() => {
          callbacks.current.get(id)?.({ type: "timeout" });
          callbacks.current.delete(id);
        }, timeout);
      }

      if (!sendMsg(msgWithId)) {
        // Asynchronously, as replies are.
        queueMicrotask(() => {
          callbacks.current.get(id)?.({ type: "websocket-closed" });
          callbacks.current.delete(id);
        });
      }
    },
    [sendMsg],
  );

  const reconnect = useCallback(() => reconnectNow.current(), []);

  return { sendMsg, requestReply, isReady, reconnect };
}
