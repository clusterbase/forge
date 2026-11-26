import { useRef } from "react";

/** Keep one mutation identity when the same submission is retried. */
export function useRetryKey() {
  const identity = useRef<{ input: string; key: string } | undefined>(
    undefined,
  );
  return {
    get(input: string) {
      if (identity.current?.input !== input) {
        identity.current = { input, key: crypto.randomUUID() };
      }
      return identity.current.key;
    },
    reset() {
      identity.current = undefined;
    },
  };
}
