import pkg from "../package.json";
import { isTauri } from "./auth";

export type LatestRelease = {
  tag: string;
  version: string;
  name?: string;
  body?: string;
  publishedAt: string;
  asset?: { name: string; url: string; size: number };
  releaseUrl: string;
};

export type UpdateCheck = { current: string; latest: LatestRelease; available: boolean };

type GithubAsset = { name?: unknown; browser_download_url?: unknown; size?: unknown };
type GithubRelease = {
  tag_name?: unknown;
  name?: unknown;
  body?: unknown;
  published_at?: unknown;
  html_url?: unknown;
  assets?: unknown;
};

export const UPDATE_CHECK_ON_STARTUP_KEY = "proxydock:update-check-on-startup";
export const UPDATE_LAST_CHECKED_KEY = "proxydock:update-last-checked";
export const UPDATE_DISMISSED_KEY_PREFIX = "proxydock:update-dismissed:";
const RELEASE_URL = "https://api.github.com/repos/catcaptions/proxy-dock/releases/latest";
const CACHE_MS = 2 * 60_000;

let versionPromise: Promise<string> | null = null;
let checkPromise: Promise<UpdateCheck> | null = null;
let checkTime = 0;

export function currentAppVersion(): Promise<string> {
  versionPromise ??= (async () => {
    if (isTauri()) {
      const { getVersion } = await import("@tauri-apps/api/app");
      return getVersion();
    }
    return pkg.version;
  })().catch((err) => {
    versionPromise = null;
    throw err;
  });
  return versionPromise;
}

export async function fetchLatestRelease(): Promise<LatestRelease> {
  let response: Response;
  try {
    response = await fetch(RELEASE_URL, { headers: { Accept: "application/vnd.github+json" } });
  } catch {
    throw new Error("Could not reach GitHub to check for updates. Check your connection and try again.");
  }
  if (!response.ok) throw new Error(`GitHub update check failed (${response.status}). Try again later.`);

  const data = (await response.json()) as GithubRelease;
  if (typeof data.tag_name !== "string" || typeof data.published_at !== "string" || typeof data.html_url !== "string") {
    throw new Error("GitHub returned an incomplete release record.");
  }
  if (!isProxyDockReleaseUrl(data.html_url)) {
    throw new Error("GitHub returned an unexpected release URL.");
  }
  const assets = Array.isArray(data.assets) ? data.assets as GithubAsset[] : [];
  return {
    tag: data.tag_name,
    version: data.tag_name.replace(/^v/i, ""),
    ...(typeof data.name === "string" ? { name: data.name } : {}),
    ...(typeof data.body === "string" ? { body: data.body } : {}),
    publishedAt: data.published_at,
    asset: pickAsset(assets),
    releaseUrl: data.html_url,
  };
}

/** Compares numeric dotted versions; missing parts are zero and suffixes after `-` are ignored. */
export function compareVersions(a: string, b: string): number {
  const parts = (value: string) => value.replace(/^v/i, "").split("-")[0].split(".").map((part) => {
    const match = part.match(/^\d+/);
    return match ? Number(match[0]) : 0;
  });
  const left = parts(a);
  const right = parts(b);
  for (let index = 0; index < Math.max(left.length, right.length); index += 1) {
    const difference = (left[index] ?? 0) - (right[index] ?? 0);
    if (difference !== 0) return difference < 0 ? -1 : 1;
  }
  return 0;
}

const REPO_RELEASE_PREFIX = "https://github.com/catcaptions/proxy-dock/";

function isProxyDockReleaseUrl(url: string): boolean {
  return url.startsWith(REPO_RELEASE_PREFIX);
}

export function pickAsset(assets: GithubAsset[]): LatestRelease["asset"] {
  const platform = `${navigator.platform} ${navigator.userAgent}`.toLowerCase();
  const named = assets.flatMap((asset) =>
    typeof asset.name === "string" && typeof asset.browser_download_url === "string" && typeof asset.size === "number" && isProxyDockReleaseUrl(asset.browser_download_url)
      ? [{ name: asset.name, url: asset.browser_download_url, size: asset.size }]
      : [],
  );
  let candidates = named.filter((asset) => {
    const name = asset.name.toLowerCase();
    if (platform.includes("win")) return name.includes("setup.exe");
    if (platform.includes("mac") || platform.includes("darwin")) return name.endsWith(".dmg");
    if (platform.includes("linux")) return name.endsWith(".appimage") || name.endsWith(".deb");
    return false;
  });
  if (platform.includes("win")) candidates = candidates.sort((a, b) => Number(b.name.toLowerCase().includes("x64-setup.exe")) - Number(a.name.toLowerCase().includes("x64-setup.exe")));
  if (platform.includes("linux")) candidates = candidates.sort((a, b) => Number(b.name.toLowerCase().endsWith(".appimage")) - Number(a.name.toLowerCase().endsWith(".appimage")));
  return candidates[0];
}

export function isUpdateAvailable(current: string, latest: string): boolean {
  return compareVersions(current, latest) < 0;
}

function storageGet(key: string): string | null {
  try {
    return localStorage.getItem(key);
  } catch {
    return null;
  }
}

function storageSet(key: string, value: string): void {
  try {
    localStorage.setItem(key, value);
  } catch {
    // Storage may be unavailable in browser preview or private contexts.
  }
}

export function startupUpdateCheckEnabled(): boolean {
  return storageGet(UPDATE_CHECK_ON_STARTUP_KEY) !== "false";
}

export function setStartupUpdateCheckEnabled(enabled: boolean): void {
  storageSet(UPDATE_CHECK_ON_STARTUP_KEY, String(enabled));
}

export function getLastUpdateCheck(): string | null {
  return storageGet(UPDATE_LAST_CHECKED_KEY);
}

export function wasUpdateDismissed(version: string): boolean {
  return storageGet(`${UPDATE_DISMISSED_KEY_PREFIX}${version}`) === "true";
}

export function dismissUpdate(version: string): void {
  storageSet(`${UPDATE_DISMISSED_KEY_PREFIX}${version}`, "true");
}

export async function checkForUpdates(force = false): Promise<UpdateCheck> {
  if (!force && checkPromise && Date.now() - checkTime < CACHE_MS) return checkPromise;
  const request = (async () => {
    try {
      const [current, latest] = await Promise.all([currentAppVersion(), fetchLatestRelease()]);
      return { current, latest, available: isUpdateAvailable(current, latest.version) };
    } finally {
      storageSet(UPDATE_LAST_CHECKED_KEY, new Date().toISOString());
    }
  })();
  checkPromise = request;
  checkTime = Date.now();
  try {
    return await request;
  } catch (error) {
    if (checkPromise === request) checkPromise = null;
    throw error;
  }
}
