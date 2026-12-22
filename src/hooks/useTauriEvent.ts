import { useEffect, useRef } from "react";
import { listenEvent, type EventName, type EventPayloads } from "@src/tauri/events";

/**
 * Listen to a backend event for as long as the component is mounted.
 *
 * The registration is asynchronous: when the unmount comes first, the
 * listener is removed as soon as it exists (the client router keeps the
 * document, and with it a leaked listener, alive). The handler may be
 * an inline function: the latest one is called, and a new one does not
 * register again.
 */
export function useTauriEvent<K extends EventName>(
	name: K,
	handler: (payload: EventPayloads[K]) => void
): void {
	const handlerRef = useRef(handler);
	useEffect(() => {
		handlerRef.current = handler;
	});
	useEffect(() => {
		let disposed = false;
		let unlisten: (() => void) | undefined;
		listenEvent(name, (payload) => handlerRef.current(payload))
			.then((fn) => {
				if (disposed) fn();
				else unlisten = fn;
			})
			.catch((err: unknown) => console.error(`could not listen for ${name}`, err));
		return () => {
			disposed = true;
			unlisten?.();
		};
	}, [name]);
}
