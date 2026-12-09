// This device's certification standing — read once for the whole app.
//
// Three places draw it and they can all be on screen together: the top bar
// (the way in, from any page), the overview (what the standing means right
// now) and the sell page (the badge on each account). A hook with its own
// state in each would poll three times and disagree for up to a minute after
// the dialog changed something, so the state lives here and they subscribe.
//
// Decided by a reviewer, so it moves on a human timescale: read every minute
// while anything is watching, and at once whenever the dialog reports a change.
// A failed read keeps the last answer rather than dropping to "not certified"
// — the server being away for a minute is not the certification going away.

import { useEffect, useSyncExternalStore } from "react";
import { invoke, inTauri, type Certification, type CertificationState } from "../lib";

const INTERVAL_MS = 60_000;

let state: CertificationState | null = null;
const listeners = new Set<() => void>();
let timer: ReturnType<typeof setInterval> | null = null;
let watchers = 0;
let inflight: Promise<void> | null = null;

function emit() {
  for (const l of listeners) l();
}

/** Read the standing now. Safe to call from anywhere; concurrent calls share one read. */
export function refreshCertification(): Promise<void> {
  if (!inTauri) return Promise.resolve();
  if (inflight) return inflight;
  inflight = invoke<CertificationState>("certification_status")
    .then((s) => {
      state = s;
      emit();
    })
    .catch(() => {})
    .finally(() => {
      inflight = null;
    });
  return inflight;
}

/** Forget the standing — on sign-out, so the next account does not see the last one's. */
export function clearCertification() {
  if (state === null) return;
  state = null;
  emit();
}

function subscribe(l: () => void) {
  listeners.add(l);
  return () => listeners.delete(l);
}

/** The whole server answer, or null until the first read lands. Polls while mounted. */
export function useCertificationState(): CertificationState | null {
  useEffect(() => {
    if (!inTauri) return;
    watchers += 1;
    if (watchers === 1) {
      void refreshCertification();
      timer = setInterval(() => void refreshCertification(), INTERVAL_MS);
    }
    return () => {
      watchers -= 1;
      if (watchers === 0 && timer) {
        clearInterval(timer);
        timer = null;
      }
    };
  }, []);
  return useSyncExternalStore(subscribe, () => state, () => state);
}

/** This machine's application, if it has ever filed one. */
export function useThisCertification(): Certification | null {
  const s = useCertificationState();
  return s?.devices.find((d) => d.this_device)?.certification ?? null;
}
