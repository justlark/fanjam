import { envContext, readEnvIdMeta } from "@/context";
import { APP_SHELL_CACHE_NAME, appShellCacheKey } from "./appShell";

const RELOADED_FOR_KEY = "stale-shell-reloaded-for";

const replaceStaleAppShell = async (): Promise<boolean> => {
  if (envContext.mode !== "custom") return false;

  try {
    const key = appShellCacheKey(window.location.href);

    // Bypass the browser cache, which may hold the same stale page.
    const response = await fetch(key, { cache: "reload" });
    if (!response.ok) return false;

    const html = await response.clone().text();
    const latestEnvId = readEnvIdMeta(new DOMParser().parseFromString(html, "text/html"));
    if (latestEnvId === undefined || latestEnvId === envContext.envId) return false;

    // If we already reloaded for this env ID and still ended up on the old one,
    // reloading again won't help. Don't get stuck in a loop.
    if (sessionStorage.getItem(RELOADED_FOR_KEY) === latestEnvId) return false;
    sessionStorage.setItem(RELOADED_FOR_KEY, latestEnvId);

    // The service worker falls back to its cached copy of the page when the
    // network is slow, so replace that too.
    if ("caches" in window) {
      const cache = await caches.open(APP_SHELL_CACHE_NAME);
      await cache.put(key, response);
    }

    window.location.reload();
    return true;
  } catch {
    return false;
  }
};

let inFlight: Promise<boolean> | undefined;

// On a custom domain, the env ID is baked into the page by the client worker.
// If the env ID has changed since this copy of the page was generated, get the
// latest copy and reload. Resolves to whether we're reloading.
//
// Several API requests tend to fail at once, so concurrent calls share one check.
export const reloadIfAppShellStale = (): Promise<boolean> =>
  (inFlight ??= replaceStaleAppShell().finally(() => {
    inFlight = undefined;
  }));
