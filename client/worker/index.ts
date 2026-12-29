import { type Fetcher, type Request } from "@cloudflare/workers-types";

interface Env {
  ASSETS: Fetcher;
  API_DOMAIN: string;
  // The hostname this worker is canonically served from (e.g. `fanjam.live`).
  // Any other hostname reaching this worker must be a custom domain.
  CLIENT_DOMAIN: string;
  INJECT_METADATA: string;
}

const rootHeaders = {
  "X-Content-Type-Options": "nosniff",
  "X-Frame-Options": "DENY",
  "Content-Security-Policy":
    "default-src 'self'; img-src 'self' https://api.fanjam.live https://api-test.fanjam.live https://static.fanjam.live https://static-test.fanjam.live; connect-src 'self' https://api.fanjam.live https://api-test.fanjam.live https://umami.fanjam.live; style-src 'self' 'unsafe-inline'; frame-ancestors 'none';",
  "Referrer-Policy": "strict-origin",
  "Strict-Transport-Security": "max-age=31536000; includeSubDomains; preload",
};

const appHeaders = {
  "X-Robots-Tag": "none",
};

interface ResponseEnvelope<T> {
  value: T;
}

const cloneResponseWithHeaders = (
  response: Response,
  headers: Record<string, string>,
): Response => {
  // Copy response headers from upstream request.
  const newHeaders = new Headers();
  for (const [key, value] of response.headers.entries()) {
    newHeaders.set(key, value);
  }

  const newResponse = new Response(response.body as ReadableStream<Uint8Array> | null, {
    status: response.status,
    statusText: response.statusText,
    headers: newHeaders,
  });

  for (const [key, value] of Object.entries(headers)) {
    newResponse.headers.set(key, value);
  }

  return newResponse;
};

interface File {
  id: string;
  name: string;
  media_type: string;
  signed_url: string;
}

// How long to wait on the API for app metadata before giving up and serving
// the defaults. The metadata only dresses up the page (title, icons, link
// previews), so it's never worth holding up a page load for it. This is a
// budget for the whole request, not for each API call; see `MetadataLoader`.
const METADATA_TIMEOUT_MS = 1000;

// How long to wait on the API to resolve a custom domain to its environment.
// Unlike the metadata, there's nothing to fall back on if this fails, so it
// gets more slack.
const DOMAIN_LOOKUP_TIMEOUT_MS = 3000;

// Fetch from the API, giving up when `signal` aborts. Resolves to `undefined`
// rather than throwing if the request fails or is aborted. Aborting also cuts
// off reading the body, so callers still need to handle that failing.
const fetchApi = async (url: string, signal: AbortSignal): Promise<Response | undefined> => {
  try {
    return await fetch(url, { signal });
  } catch {
    return undefined;
  }
};

interface AppInfo {
  env_name?: string;
  name?: string;
  description?: string;
}

const getAppInfo = async (
  apiDomain: string,
  envId: string,
  signal: AbortSignal,
): Promise<AppInfo> => {
  const response = await fetchApi(`https://${apiDomain}/apps/${envId}/info`, signal);

  if (!response?.ok) {
    return {};
  }

  try {
    const body = await response.json();
    return (body as ResponseEnvelope<AppInfo>).value;
  } catch {
    return {};
  }
};

const getFiles = async (apiDomain: string, envId: string): Promise<Array<File>> => {
  const response = await fetch(`https://${apiDomain}/apps/${envId}/files`);

  if (!response.ok) {
    return [];
  }

  try {
    const body = await response.json();
    return (body as ResponseEnvelope<{ files: Array<File> }>).value.files;
  } catch {
    return [];
  }
};

interface AppConfig {
  // The canonical env ID, which differs from the requested one if that was an
  // alias. Absent on responses from a server predating this field.
  env_id?: string;
  app_domain?: string;
  use_custom_icon: boolean;
  favicon_name?: string;
  opengraph_icon_name?: string;
  opengraph_icon_type?: string;
  opengraph_icon_alt?: string;
  use_pwa?: boolean;
  pwa_short_app_name?: string;
  pwa_background_color?: string;
  pwa_icon_any_name?: string;
  pwa_icon_any_type?: string;
  pwa_icon_any_sizes?: string;
  pwa_icon_maskable_name?: string;
  pwa_icon_maskable_type?: string;
  pwa_icon_maskable_sizes?: string;
}

const getAppConfig = async (
  apiDomain: string,
  envId: string,
  signal: AbortSignal,
): Promise<AppConfig> => {
  const response = await fetchApi(`https://${apiDomain}/apps/${envId}/config`, signal);

  if (!response?.ok) {
    return {
      use_custom_icon: false,
    };
  }

  try {
    const body = await response.json();
    return body as AppConfig;
  } catch {
    return {
      use_custom_icon: false,
    };
  }
};

// Fetches the app metadata for one request. Each piece is fetched at most
// once, since the config is needed both for the custom domain redirect and for
// the page itself. The calls share a single `METADATA_TIMEOUT_MS` deadline,
// starting from the first one, so a hanging API delays the page by that much in
// total, rather than once per call.
interface MetadataLoader {
  info: () => Promise<AppInfo>;
  config: () => Promise<AppConfig>;
}

const createMetadataLoader = (apiDomain: string, envId: string): MetadataLoader => {
  let deadline: AbortSignal | undefined;
  let info: Promise<AppInfo> | undefined;
  let config: Promise<AppConfig> | undefined;

  const signal = () => (deadline ??= AbortSignal.timeout(METADATA_TIMEOUT_MS));

  return {
    info: () => (info ??= getAppInfo(apiDomain, envId, signal())),
    config: () => (config ??= getAppConfig(apiDomain, envId, signal())),
  };
};

type DomainLookup =
  | { status: "found"; envId: string }
  // The API says this hostname isn't mapped to any environment.
  | { status: "not-found" }
  // We couldn't find out, because the API failed or timed out.
  | { status: "unavailable" };

const resolveCustomHostname = async (
  apiDomain: string,
  hostname: string,
): Promise<DomainLookup> => {
  const response = await fetchApi(
    `https://${apiDomain}/domains/${encodeURIComponent(hostname)}`,
    AbortSignal.timeout(DOMAIN_LOOKUP_TIMEOUT_MS),
  );

  if (response === undefined) {
    return { status: "unavailable" };
  }

  // Only a definite answer from the API means the domain is unknown. Anything
  // else, like a 5xx while KV is having a bad day, is transient, and treating
  // it as unknown would take down every page on the domain.
  if (response.status === 404 || response.status === 400) {
    return { status: "not-found" };
  }

  if (!response.ok) {
    return { status: "unavailable" };
  }

  try {
    const body = await response.json();
    const envId = (body as { env_id?: string }).env_id;
    return envId ? { status: "found", envId } : { status: "unavailable" };
  } catch {
    return { status: "unavailable" };
  }
};

// Resolve a custom domain to its env ID, or produce the response to send if we
// can't.
const lookupCustomHostname = async (env: Env, hostname: string): Promise<string | Response> => {
  const lookup = await resolveCustomHostname(env.API_DOMAIN, hostname);

  switch (lookup.status) {
    case "found":
      return lookup.envId;
    case "not-found":
      // The request reached the worker on a hostname that isn't the default
      // and isn't mapped to any env. Return with a 404 Not Found instead of
      // serving the client app with broken metadata.
      return new Response("Not Found", { status: 404 });
    case "unavailable":
      // The service worker falls back to the cached app shell on a 5xx, so
      // returning visitors don't see this.
      return new Response("Service Unavailable", {
        status: 503,
        headers: { "Retry-After": "5", "Cache-Control": "no-store" },
      });
  }
};

const fileToResponseHeaders = (file: File): Record<string, string> => ({
  "Content-Type": file.media_type,
  "Content-Disposition": `inline; filename="${file.name}"`,
});

const assetUrl = (apiDomain: string, envId: string, assetName: string): string =>
  `https://${apiDomain}/apps/${envId}/assets/${assetName}`;

const escapeRegex = (value: string): string => value.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");

const appPathRegex = new RegExp(`^/app/([^/]+)(?:/|$)`);

const matchFilePath = (pathname: string, publicPrefix: string): string | undefined => {
  const escaped = escapeRegex(publicPrefix);
  const match = new RegExp(`^${escaped}files/([^/]+)/?$`).exec(pathname);
  return match?.[1];
};

const matchManifestPath = (pathname: string, publicPrefix: string): boolean => {
  const escaped = escapeRegex(publicPrefix);
  return new RegExp(`^${escaped}app\\.webmanifest/?$`).test(pathname);
};

const interceptFileRequest = async (
  requestUrl: URL,
  env: Env,
  envId: string,
  publicPrefix: string,
): Promise<Response | undefined> => {
  const fileId = matchFilePath(requestUrl.pathname, publicPrefix);
  if (!fileId) return undefined;

  const files = await getFiles(env.API_DOMAIN, envId);
  const file = files.find((f) => f.id === fileId);
  if (!file) return undefined;

  const fileResponse = await fetch(file.signed_url);
  return cloneResponseWithHeaders(fileResponse, fileToResponseHeaders(file));
};

const webManifestResponse = async (
  requestUrl: URL,
  env: Env,
  envId: string,
  publicPrefix: string,
  metadata: MetadataLoader,
): Promise<Response | undefined> => {
  if (!matchManifestPath(requestUrl.pathname, publicPrefix)) {
    return undefined;
  }

  // These two don't depend on each other, so fetch them concurrently rather
  // than paying two serial round trips on the way to rendering the page.
  const [appInfo, appConfig] = await Promise.all([metadata.info(), metadata.config()]);

  // Without a manifest, the browser won't offer to install the app. Answer
  // with a 404 rather than letting the request fall through to the CDN, which
  // would serve up the app shell instead.
  if (appConfig.use_pwa === false) {
    return new Response("Not Found", {
      status: 404,
      headers: { "Cache-Control": "no-cache" },
    });
  }

  const mountUrl = `${requestUrl.origin}${publicPrefix}`;

  const webManifest = {
    id: mountUrl,
    name: appInfo.name ?? "FanJam",
    short_name: appConfig.pwa_short_app_name ?? appInfo.name ?? "FanJam",
    description: appInfo.description,
    scope: mountUrl,
    start_url: mountUrl,
    display: "standalone",
    background_color: appConfig.pwa_background_color,
    icons: [
      {
        src:
          appConfig.use_custom_icon && appConfig.pwa_icon_any_name !== undefined
            ? assetUrl(env.API_DOMAIN, envId, appConfig.pwa_icon_any_name)
            : `${requestUrl.origin}/icons/icon.png`,
        type:
          appConfig.use_custom_icon && appConfig.pwa_icon_any_type !== undefined
            ? appConfig.pwa_icon_any_type
            : "image/png",
        sizes:
          appConfig.use_custom_icon && appConfig.pwa_icon_any_sizes !== undefined
            ? appConfig.pwa_icon_any_sizes
            : undefined,
        purpose: "any",
      },
      {
        src:
          appConfig.use_custom_icon && appConfig.pwa_icon_maskable_name !== undefined
            ? assetUrl(env.API_DOMAIN, envId, appConfig.pwa_icon_maskable_name)
            : `${requestUrl.origin}/icons/icon-maskable.png`,
        type:
          appConfig.use_custom_icon && appConfig.pwa_icon_maskable_type !== undefined
            ? appConfig.pwa_icon_maskable_type
            : "image/png",
        sizes:
          appConfig.use_custom_icon && appConfig.pwa_icon_maskable_sizes !== undefined
            ? appConfig.pwa_icon_maskable_sizes
            : undefined,
        purpose: "maskable",
      },
    ],
  };

  return new Response(JSON.stringify(webManifest), {
    status: 200,
    headers: {
      "Content-Type": "application/manifest+json",
      "Cache-Control": "no-cache",
    },
  });
};

const injectWebManifestLink = (
  requestUrl: URL,
  publicPrefix: string,
  response: Response,
): Response => {
  const webManifestUrl = `${requestUrl.origin}${publicPrefix}app.webmanifest`;

  return new HTMLRewriter()
    .on("head", {
      element(element: Element) {
        element.append(`<link rel="manifest" href="${webManifestUrl}" />`, { html: true });
      },
    })
    .transform(response);
};

// Inject the resolved env ID as a meta tag so the Vue app can read it
// synchronously at boot and choose its routing mode:
// - `/` routes when using a custom domain.
// - `/app/:envId/` routes when using the default domain.
const injectEnvIdMeta = (envId: string, response: Response): Response => {
  return new HTMLRewriter()
    .on("head", {
      element(element: Element) {
        element.append(`<meta name="fanjam-env" content="${envId}" />`, { html: true });
      },
    })
    .transform(response);
};

const injectAppMetadata = async (
  env: Env,
  envId: string,
  metadata: MetadataLoader,
  response: Response,
): Promise<Response> => {
  // These two don't depend on each other, so fetch them concurrently rather
  // than paying two serial round trips on the way to rendering the page.
  const [appInfo, appConfig] = await Promise.all([metadata.info(), metadata.config()]);

  return (
    new HTMLRewriter()
      .on("head > title", {
        element(element: Element) {
          if (appInfo.name) {
            element.setInnerContent(appInfo.name);
          }
        },
      })
      .on("head > meta[name='description']", {
        element(element: Element) {
          if (appInfo.description) {
            element.setAttribute("content", appInfo.description);
          }
        },
      })
      .on("head > link[rel='icon']", {
        element(element: Element) {
          if (appConfig.use_custom_icon && appConfig.favicon_name) {
            const iconUrl = assetUrl(env.API_DOMAIN, envId, appConfig.favicon_name);
            element.setAttribute("href", iconUrl);
          }
        },
      })
      .on("head > meta[property='og:title']", {
        element(element: Element) {
          if (appInfo.name) {
            element.setAttribute("content", appInfo.name);
          }
        },
      })
      .on("head > meta[property='og:description']", {
        element(element: Element) {
          if (appInfo.description) {
            element.setAttribute("content", appInfo.description);
          }
        },
      })
      .on("head > meta[property='og:image']", {
        element(element: Element) {
          if (appConfig.use_custom_icon && appConfig.opengraph_icon_name) {
            const iconUrl = assetUrl(env.API_DOMAIN, envId, appConfig.opengraph_icon_name);
            element.setAttribute("content", iconUrl);
          }
        },
      })
      .on("head > meta[property='og:image:type']", {
        element(element: Element) {
          if (appConfig.use_custom_icon) {
            if (appConfig.opengraph_icon_type) {
              element.setAttribute("content", appConfig.opengraph_icon_type);
            } else {
              element.remove();
            }
          }
        },
      })
      .on("head > meta[property='og:image:alt']", {
        element(element: Element) {
          if (appConfig.use_custom_icon) {
            if (appConfig.opengraph_icon_alt) {
              element.setAttribute("content", appConfig.opengraph_icon_alt);
            } else {
              element.remove();
            }
          }
        },
      })
      .on("head > meta[property='twitter:title']", {
        element(element: Element) {
          if (appInfo.name) {
            element.setAttribute("content", appInfo.name);
          }
        },
      })
      .on("head > meta[property='twitter:description']", {
        element(element: Element) {
          if (appInfo.description) {
            element.setAttribute("content", appInfo.description);
          }
        },
      })
      .on("head > meta[property='twitter:image']", {
        element(element: Element) {
          if (appConfig.use_custom_icon && appConfig.opengraph_icon_name) {
            const iconUrl = assetUrl(env.API_DOMAIN, envId, appConfig.opengraph_icon_name);
            element.setAttribute("content", iconUrl);
          }
        },
      })
      .on("head > meta[property='twitter:image:alt']", {
        element(element: Element) {
          if (appConfig.use_custom_icon) {
            if (appConfig.opengraph_icon_alt) {
              element.setAttribute("content", appConfig.opengraph_icon_alt);
            } else {
              element.remove();
            }
          }
        },
      })
      // We use Umami for privacy-preserving analytics. Here we're configuring it
      // to tag requests by environment name.
      .on("head > script[src='/stats.js']", {
        element(element: Element) {
          if (appInfo.env_name) {
            element.setAttribute("data-tag", `env/${appInfo.env_name}`);
          }
        },
      })
      .transform(response)
  );
};

// Set the Umami tag to "home" for non-app pages so we can track traffic to the
// homepage. The reason why we don't set this as the default `data-tag` in the
// `index.html` is to prevent Playwright tests and invalid app IDs from
// polluting our Umami metrics. Those requests will still be reported to Umami,
// but they won't have a tag, so we can filter them out.
const injectHomeMetadata = (response: Response): Response => {
  return new HTMLRewriter()
    .on("head > script[src='/stats.js']", {
      element(element: Element) {
        element.setAttribute("data-tag", "home");
      },
    })
    .transform(response);
};

const STATS_SCRIPT_URL = "https://umami.fanjam.live/script.js";

// We can reduce the load on the upstream Umami server considerably by caching
// its client script. This script only changes when we upgrade Umami, so a long
// cache TTL is fine.
const STATS_EDGE_TTL_SECONDS = 60 * 60;

// Serve the Umami tracking script, from the edge cache when we can.
const statsScriptResponse = async (requestUrl: URL, ctx: ExecutionContext): Promise<Response> => {
  const cache = caches.default;

  // Normalize the cache key, so a query string can't bypass the cache.
  const cacheKey = `${requestUrl.origin}/stats.js`;

  const cached = await cache.match(cacheKey);
  if (cached) {
    return cached;
  }

  const upstream = await fetch(STATS_SCRIPT_URL);

  // Don't cache errors; just pass them through as before.
  if (!upstream.ok) {
    return upstream;
  }

  const response = cloneResponseWithHeaders(upstream, {
    // Browsers get Umami's own caching policy; `s-maxage` sets how long the
    // edge cache holds it.
    "Cache-Control": `public, max-age=86400, must-revalidate, s-maxage=${String(STATS_EDGE_TTL_SECONDS)}`,
  });

  // Don't hold up the response on writing to the cache.
  ctx.waitUntil(cache.put(cacheKey, response.clone()));

  return response;
};

const isHtmlResponse = (response: Response): boolean => {
  const contentType = response.headers.get("Content-Type") ?? "";
  return contentType.toLowerCase().split(";")[0].trim() == "text/html";
};

// Fetch from the CDN, ignoring any version of the file the browser already has.
//
// We rewrite the HTML with data that can change without a new deployment, like
// the env ID. The CDN only knows about the original `index.html`, so if we
// passed on conditional requests, it would answer with a 304 Not Modified, and
// the browser would keep using a page with outdated data.
const fetchAssetUnconditionally = async (request: Request, env: Env): Promise<Response> => {
  const headers = new Headers(request.headers as unknown as HeadersInit);
  headers.delete("If-None-Match");
  headers.delete("If-Modified-Since");

  return await env.ASSETS.fetch(request.url, {
    method: request.method,
    headers,
    // Pass redirects (e.g. from `/index.html` to `/`) on to the browser.
    redirect: "manual",
  });
};

export default {
  async fetch(request: Request, env: Env, ctx: ExecutionContext) {
    const requestUrl = new URL(request.url);

    // uBlock Origin seems to block Umami's tracking script. To work around
    // that, we proxy it through this worker. I'm generally not a fan of trying
    // to circumvent privacy tools, but under the circumstances I think it's
    // justified. We're deliberately using a self-hosted analytics solution
    // because I care about my users' privacy.
    if (requestUrl.pathname === "/stats.js") {
      return await statsScriptResponse(requestUrl, ctx);
    }

    // We can short-circuit if the client is requesting the `/version.json`.
    if (requestUrl.pathname === "/version.json") {
      return cloneResponseWithHeaders(await env.ASSETS.fetch(request), {
        ...rootHeaders,
        "Cache-Control": "no-cache",
      });
    }

    const onDefaultHostname =
      requestUrl.hostname === env.CLIENT_DOMAIN || requestUrl.hostname === "localhost";

    // Resolve the env ID and the path prefix the app is mounted at from the
    // request hostname and path.
    let envId: string | undefined;
    let publicPrefix: string | undefined;

    if (onDefaultHostname) {
      const match = appPathRegex.exec(requestUrl.pathname);
      if (match) {
        envId = match[1];
        publicPrefix = `/app/${envId}/`;
      }
    } else {
      publicPrefix = "/";

      // On a custom domain, only the HTML, attachments and the web manifest
      // depend on which environment the domain belongs to. Everything else (JS
      // and CSS chunks, fonts, icons) is the same build for every environment,
      // so serving it shouldn't wait on the domain lookup, or fail with it.
      // That matters most while the service worker is installing, when it
      // fetches every precached asset at once. We resolve the domain here for
      // attachments and the manifest, and further down once we know the
      // response is HTML.
      if (
        matchFilePath(requestUrl.pathname, publicPrefix) !== undefined ||
        matchManifestPath(requestUrl.pathname, publicPrefix)
      ) {
        const resolved = await lookupCustomHostname(env, requestUrl.hostname);
        if (resolved instanceof Response) {
          return resolved;
        }

        envId = resolved;
      }
    }

    // The env ID is settled at most once per request, at whichever point we
    // learn it, so one loader serves the whole request.
    let metadata: MetadataLoader | undefined;
    const metadataFor = (envId: string): MetadataLoader =>
      (metadata ??= createMetadataLoader(env.API_DOMAIN, envId));

    // When an environment has a custom domain configured, requests to the
    // default domain should redirect to the custom domain. We send `Cache-Control:
    // no-cache` so that if an environment gets a custom domain added or removed,
    // the change takes effect immediately.
    if (onDefaultHostname && envId && publicPrefix) {
      const loader = metadataFor(envId);

      // If we'll need the info too, for the page or the web manifest, start
      // fetching it now, so it runs alongside the config rather than after it.
      // Otherwise, it would only get whatever is left of the shared deadline.
      const needsInfo =
        matchManifestPath(requestUrl.pathname, publicPrefix) ||
        (env.INJECT_METADATA === "true" &&
          matchFilePath(requestUrl.pathname, publicPrefix) === undefined);

      if (needsInfo) {
        void loader.info();
      }

      const config = await loader.config();

      if (config.app_domain) {
        const remainingPath = requestUrl.pathname.slice(`/app/${envId}`.length) || "/";
        const target = `https://${config.app_domain}${remainingPath}${requestUrl.search}${requestUrl.hash}`;

        return new Response(null, {
          status: 301,
          headers: {
            Location: target,
            "Cache-Control": "no-cache",
          },
        });
      }

      // If this is an alias, redirect to the canonical env ID. We compare the
      // paths as they'd appear in the URL, rather than the IDs, so that a
      // difference in percent-encoding can't cause a redirect loop.
      if (config.env_id) {
        const target = new URL(requestUrl);
        const remainingPath = requestUrl.pathname.slice(`/app/${envId}`.length);
        target.pathname = `/app/${encodeURIComponent(config.env_id)}${remainingPath}`;

        if (target.pathname !== requestUrl.pathname) {
          return new Response(null, {
            status: 301,
            headers: {
              Location: target.toString(),
              "Cache-Control": "no-cache",
            },
          });
        }
      }
    }

    // If this is the URL of a NocoDB attachment, get its signed URL and return
    // the file instead of forwarding the request to the CDN. We do this so
    // that attachments from NocoDB are served from this domain (instead of
    // from the signed S3 URL) and therefore can be cached by the service
    // worker.
    if (envId && publicPrefix) {
      const fileResponse = await interceptFileRequest(requestUrl, env, envId, publicPrefix);
      if (fileResponse) {
        return fileResponse;
      }

      // If this is the URL of a web manifest, generate it instead of forwarding
      // the request to the CDN.
      const webManifest = await webManifestResponse(
        requestUrl,
        env,
        envId,
        publicPrefix,
        metadataFor(envId),
      );
      if (webManifest) {
        return webManifest;
      }
    }

    // Anything that isn't a build asset could turn out to be HTML, because of the
    // SPA fallback.
    const isBuildAsset = /^\/(?:assets|icons)\//.test(requestUrl.pathname);

    const response = isBuildAsset
      ? await env.ASSETS.fetch(request)
      : await fetchAssetUnconditionally(request, env);

    // Build assets are never HTML. If one is missing (e.g. while a deploy is
    // still propagating to all CDN edge locations), the SPA fallback would
    // return the `index.html` with a 200 OK, and the service worker would
    // precache it under the asset's URL. Because the service worker is caching
    // an HTML file as a JS file, the browser reports it as "corrupted",
    // leaving the app on a black screen until that user clears their cache.
    //
    // Returning a 404 Not Found makes the precache install fail instead, so
    // the browser keeps the old service worker and retries later.
    //
    // These prefixes must cover everything the service worker precaches; see
    // `globPatterns` and `includeAssets` in `vite.config.ts`.
    if (isBuildAsset && isHtmlResponse(response)) {
      return new Response("Not found", {
        status: 404,
        headers: { "Content-Type": "text/plain", "Cache-Control": "no-store" },
      });
    }

    let newResponse = cloneResponseWithHeaders(response, {});

    if (!onDefaultHostname && envId === undefined && isHtmlResponse(newResponse)) {
      const resolved = await lookupCustomHostname(env, requestUrl.hostname);
      if (resolved instanceof Response) {
        return resolved;
      }

      envId = resolved;
    }

    for (const [key, value] of Object.entries(rootHeaders)) {
      newResponse.headers.set(key, value);
    }

    if (envId !== undefined || !onDefaultHostname) {
      for (const [key, value] of Object.entries(appHeaders)) {
        newResponse.headers.set(key, value);
      }
    }

    // These describe the original `index.html`, not the page we're about to
    // generate from it. See `fetchAssetUnconditionally`.
    if (isHtmlResponse(newResponse)) {
      newResponse.headers.delete("ETag");
      newResponse.headers.delete("Last-Modified");
    }

    // Make sure we only rewrite HTML responses.
    if (envId && publicPrefix && isHtmlResponse(newResponse)) {
      if (env.INJECT_METADATA === "true") {
        newResponse = await injectAppMetadata(env, envId, metadataFor(envId), newResponse);
      }

      const { use_pwa } = await metadataFor(envId).config();
      if (use_pwa !== false) {
        newResponse = injectWebManifestLink(requestUrl, publicPrefix, newResponse);
      }

      if (!onDefaultHostname) {
        newResponse = injectEnvIdMeta(envId, newResponse);
      }
    } else if (!envId && isHtmlResponse(newResponse) && env.INJECT_METADATA === "true") {
      newResponse = injectHomeMetadata(newResponse);
    }

    return newResponse;
  },
};
