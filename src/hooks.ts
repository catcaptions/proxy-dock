import { useCallback, useEffect, useRef, useState } from "react";
import { apiGet } from "./api";
import type { UsageSummary } from "./api";
import { listLinkedAccounts, refreshQuotaForAccount } from "./auth";
import type { LocalAccountMeta } from "./auth";

export type RangeKey = "24h" | "7d" | "30d";

// Local aggregates are cheap to refresh; external quota APIs need a longer interval.
// Both pollers pause in hidden tabs.
export const USAGE_POLL_MS = 30_000;
export const QUOTA_POLL_MS = 5 * 60_000;

export function rangeSince(range: RangeKey): string {
  const hours = range === "24h" ? 24 : range === "7d" ? 7 * 24 : 30 * 24;
  return new Date(Date.now() - hours * 3600 * 1000).toISOString();
}

export type UsageState =
  | { state: "loading" }
  | { state: "empty"; summary: UsageSummary; updatedAt?: string }
  | { state: "ready"; summary: UsageSummary; updatedAt?: string }
  | { state: "error"; message: string };

/**
 * Gateway usage summary (+ optional model/day groups) for a time range.
 * Empty (zero requests) is its own state — never rendered as $0.00 fact.
 */
export function useUsageSummary(range: RangeKey, groupBy?: "provider" | "model" | "day"): UsageState {
  const [value, setValue] = useState<UsageState>({ state: "loading" });
  const valueRef = useRef(value);
  useEffect(() => {
    let cancelled = false;
    let inFlight = false;
    let lastAttempt = 0;
    let controller: AbortController | null = null;
    const group = groupBy ? `&group_by=${groupBy}` : "";
    const update = (next: UsageState) => {
      valueRef.current = next;
      setValue(next);
    };
    update({ state: "loading" });

    const fetchUsage = async () => {
      if (cancelled || document.hidden || inFlight) return;
      inFlight = true;
      lastAttempt = Date.now();
      controller = new AbortController();
      try {
        const since = encodeURIComponent(rangeSince(range));
        const summary = await apiGet<UsageSummary>(`/api/usage/summary?since=${since}${group}`, {
          signal: controller.signal,
        });
        if (cancelled || controller.signal.aborted) return;
        const updatedAt = new Date().toISOString();
        update(summary.requests === 0 ? { state: "empty", summary, updatedAt } : { state: "ready", summary, updatedAt });
      } catch (err: unknown) {
        if (cancelled || controller.signal.aborted || (err instanceof DOMException && err.name === "AbortError")) return;
        if (valueRef.current.state !== "ready" && valueRef.current.state !== "empty") {
          update({ state: "error", message: err instanceof Error ? err.message : "Usage unavailable." });
        }
      } finally {
        inFlight = false;
      }
    };
    const poll = () => {
      if (!document.hidden) void fetchUsage();
    };

    void fetchUsage();
    const timer = setInterval(poll, USAGE_POLL_MS);
    const onVisibilityChange = () => {
      // Interval ticks fetch unconditionally (in-flight guarded above); the
      // elapsed check only stops a refetch-on-return double-hit.
      if (!document.hidden && Date.now() - lastAttempt >= USAGE_POLL_MS) void fetchUsage();
    };
    document.addEventListener("visibilitychange", onVisibilityChange);
    return () => {
      cancelled = true;
      clearInterval(timer);
      document.removeEventListener("visibilitychange", onVisibilityChange);
      controller?.abort();
    };
  }, [range, groupBy]);
  return value;
}

// Shared across mounts: navigating pages must not start a second quota
// batch while one is still running. When a batch settles, every mounted
// hook is notified so a page that arrived mid-batch still reloads (and
// queues a replacement run) instead of waiting for the next tick.
let quotaInFlight = false;
const quotaSettledListeners = new Set<() => void>();

function notifyQuotaSettled(): void {
  for (const listener of [...quotaSettledListeners]) {
    try {
      listener();
    } catch {
      // one hook's callback must not stop the others
    }
  }
}

/** Refresh provider quotas sequentially without surfacing background failures. */
export function useAutoQuotaRefresh(accounts: LocalAccountMeta[], onDone?: () => void): void {
  const accountsRef = useRef(accounts);
  accountsRef.current = accounts;
  const accountKey = accounts.map((account) => `${account.provider}:${account.accountId}`).join("|");

  useEffect(() => {
    let cancelled = false;
    let lastAttempt = 0;
    let bounced = false;
    const refreshAll = async () => {
      if (cancelled || document.hidden || quotaInFlight) {
        if (quotaInFlight && !cancelled) bounced = true;
        return;
      }
      quotaInFlight = true;
      bounced = false;
      lastAttempt = Date.now();
      let refreshed = false;
      try {
        for (const account of accountsRef.current) {
          if (cancelled || document.hidden) break;
          try {
            await refreshQuotaForAccount(account);
            refreshed = true;
          } catch {
            // Automatic refreshes keep the last-known quota without error banners.
          }
        }
      } finally {
        quotaInFlight = false;
        if (!cancelled && refreshed) onDone?.();
        notifyQuotaSettled();
      }
    };
    const onSettled = () => {
      if (cancelled) return;
      if (bounced) {
        // Mounted while another page's batch was running: the batch may
        // not have reached this page's accounts — run a replacement batch.
        void refreshAll();
      } else {
        onDone?.();
      }
    };
    const poll = () => {
      if (!document.hidden) void refreshAll();
    };

    void refreshAll();
    const timer = setInterval(poll, QUOTA_POLL_MS);
    const onVisibilityChange = () => {
      if (!document.hidden && Date.now() - lastAttempt >= QUOTA_POLL_MS) void refreshAll();
    };
    document.addEventListener("visibilitychange", onVisibilityChange);
    quotaSettledListeners.add(onSettled);
    return () => {
      cancelled = true;
      clearInterval(timer);
      document.removeEventListener("visibilitychange", onVisibilityChange);
      quotaSettledListeners.delete(onSettled);
    };
  }, [accountKey, onDone]);
}

/**
 * Gateway presence probe (single copy). `null` while probing, `true` when
 * `/api/health` answers, `false` when the desktop app isn't running (preview
 * without gateway). Re-probed every 20s so the banner clears itself when a
 * restarted gateway comes back — a one-shot probe would latch `false`
 * forever on a page loaded during a restart. Pages show one banner for
 * `false` instead of a wall of per-section proxy errors.
 */
export function useGatewayStatus(): boolean | null {
  const [status, setStatus] = useState<boolean | null>(null);
  useEffect(() => {
    let cancelled = false;
    const probe = () => {
      apiGet<{ ok: boolean }>("/api/health")
        .then(() => {
          if (!cancelled) setStatus(true);
        })
        .catch(() => {
          if (!cancelled) setStatus(false);
        });
    };
    probe();
    const timer = setInterval(probe, 20_000);
    return () => {
      cancelled = true;
      clearInterval(timer);
    };
  }, []);
  return status;
}

/** Linked accounts across providers (single copy — Home and provider pages
 * share this hook instead of duplicating reload logic). */
export function useLinkedAccounts(): { accounts: LocalAccountMeta[]; reload: () => void } {
  const [accounts, setAccounts] = useState<LocalAccountMeta[]>([]);
  const reload = useCallback(() => {
    void listLinkedAccounts()
      .then(setAccounts)
      .catch(() => setAccounts([]));
  }, []);
  useEffect(reload, [reload]);
  return { accounts, reload };
}

/** Per-account quota refresh with inline errors (single copy). */
export function useQuotaRefresh(onDone?: () => void): {
  refreshing: string | null;
  error: string | null;
  refresh: (account: LocalAccountMeta) => void;
} {
  const [refreshing, setRefreshing] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const inFlightRef = useRef(false);
  const refresh = useCallback(
    (account: LocalAccountMeta) => {
      if (inFlightRef.current || refreshing) return;
      inFlightRef.current = true;
      setError(null);
      setRefreshing(`${account.provider}:${account.accountId}`);
      void refreshQuotaForAccount(account)
        .then(() => onDone?.())
        .catch((err: unknown) => {
          setError(err instanceof Error ? err.message : "Quota refresh failed.");
        })
        .finally(() => {
          inFlightRef.current = false;
          setRefreshing(null);
        });
    },
    [refreshing, onDone],
  );
  return { refreshing, error, refresh };
}
