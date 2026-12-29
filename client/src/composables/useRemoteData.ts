import {
  type Ref,
  type MaybeRefOrGetter,
  type DeepReadonly,
  toValue,
  toRef,
  provide,
  onMounted,
  onScopeDispose,
  inject,
  ref,
  shallowRef,
  computed,
  watch,
  nextTick,
} from "vue";
import { useRoute, useRouter } from "vue-router";
import api, {
  type Announcement,
  type ApiResult,
  type Config,
  type Event,
  type Info,
  type Page,
  type Location,
  type Person,
  type Vendor,
  type VendorPage,
} from "@/utils/api";
import { envContext } from "@/context";
import useEnvId from "./useEnvId";
import useScheduleSync from "./useScheduleSync";
import { onIdle } from "@/utils/idle";
import { cacheAppShell, prefetchFiles } from "@/utils/prefetch";
import { reloadIfAppShellStale } from "@/utils/staleShell";
import { useAppPath } from "./useAppUrl";

export type FetchResult<T> =
  | { status: "success"; value: T }
  | { status: "pending" }
  | { status: "error"; code: number | "offline" | "outdated" };

// The status views switch on. `"offline"` and `"unauthorized"` are derived from
// the error code rather than being their own `FetchResult` variants, so the code
// stays the single source of truth for why a fetch failed.
type FetchStatus = FetchResult<unknown>["status"] | "offline" | "unauthorized";

// An API endpoint is either refetched on every reload (`"global"`), or only on
// specific routes.
type FetchPolicy = "global" | ReadonlyArray<string>;

const matchesRoute = (policy: FetchPolicy, routeName: string | undefined): boolean =>
  policy === "global" || (routeName !== undefined && policy.includes(routeName));

// Set when the API schema version changes, meaning the server reports a
// version this build of the client cannot read.
export const updateRequired = ref(false);

interface StoredValue<T> {
  instance: string;
  // When the server last refetched this entry, as epoch milliseconds.
  fetched_at?: number;
  value: T;
}

const unwrapFetchValue = <T>(result: Readonly<Ref<FetchResult<T>>>): Readonly<Ref<T | undefined>> =>
  computed(() => (result.value.status === "success" ? result.value.value : undefined));

const unwrapFetchArray = <T>(
  result: Readonly<Ref<FetchResult<Array<T>>>>,
): Readonly<Ref<Array<T>>> =>
  computed(() => (result.value.status === "success" ? result.value.value : []));

const unwrapFetchStatus = (
  result: Readonly<Ref<FetchResult<unknown>>>,
): Readonly<Ref<FetchStatus>> =>
  computed(() => {
    if (result.value.status !== "error") return result.value.status;

    switch (result.value.code) {
      case "offline":
        return "offline";
      case 401:
        return "unauthorized";
      default:
        return "error";
    }
  });

const setResultIfModified = <T>(
  result: Ref<FetchResult<T>>,
  value: T,
  serialize: (data: T) => unknown,
) => {
  if (
    result.value.status !== "success" ||
    JSON.stringify(serialize(result.value.value)) !== JSON.stringify(serialize(value))
  ) {
    result.value = { status: "success", value };
  }
};

const storageKey = (key: string): string => `store:${key}`;

const setItem = (key: string, value: unknown): void => {
  try {
    localStorage.setItem(storageKey(key), JSON.stringify(value));
  } catch (error) {
    console.error(`Failed to write ${storageKey(key)} to local storage.`, error);
  }
};

const getItem = <T>(key: string): StoredValue<T> | undefined => {
  const serialized = localStorage.getItem(storageKey(key));
  return serialized ? (JSON.parse(serialized) as StoredValue<T>) : undefined;
};

// Rewrite when the data was last refetched, leaving the value itself alone.
const setStoredFetchedAt = (key: string, fetchedAt: number): void => {
  const stored = getItem<unknown>(key);
  if (stored === undefined) return;
  setItem(key, { ...stored, fetched_at: fetchedAt });
};

const useRemoteDataInner = <T, S>({
  key,
  instance,
  result,
  fetcher,
  toCache,
  fromCache,
  fetchPolicy,
}: {
  key: string;
  instance: Readonly<Ref<string>>;
  result: Ref<FetchResult<T>>;
  fetcher: () => Promise<ApiResult<T>>;
  // Some values may need to be serialized manually before being stored.
  toCache: (data: T) => S;
  fromCache: (data: S) => T;
  fetchPolicy: FetchPolicy;
}): {
  key: string;
  reload: () => Promise<void>;
  invalidate: () => void;
} => {
  const route = useRoute();
  const router = useRouter();

  const shouldFetch = (): boolean => matchesRoute(fetchPolicy, route.name as string | undefined);

  const BASE_RETRY_DELAY_MS = 1500;

  const MAX_RETRIES = 3;

  let retryCount = 0;
  let retryTimeout: ReturnType<typeof setTimeout> | undefined;

  // Set once the view that owns this data source goes away.
  let disposed = false;

  const cancelRetry = () => {
    if (retryTimeout !== undefined) {
      clearTimeout(retryTimeout);
      retryTimeout = undefined;
    }
  };

  // Every view mounts its own data sources, and the next view refetches on
  // mount. So once this view is gone, its retries would only duplicate that
  // fetch, and its retry chain alongside the next view's. Stop them, including
  // any a fetch still in flight would otherwise schedule when it comes back.
  onScopeDispose(() => {
    disposed = true;
    cancelRetry();
  });

  // Retry with exponential backoff, jittered across half the delay. The jitter
  // matters: clients go stale together, because they go stale when the shared
  // edge cache entry expires. Without jitter they'd all come back in lockstep,
  // and that synchronized burst is what turns a slow upstream into a dead one.
  const scheduleRetry = () => {
    if (disposed || retryCount >= MAX_RETRIES) return;
    const delay = BASE_RETRY_DELAY_MS * Math.pow(2, retryCount);
    const jittered = delay * (0.5 + Math.random() * 0.5);
    retryCount++;

    // Two reloads can overlap (say, the one on mount and one from a push
    // notification), and if both come back stale, both land here. Replace the
    // pending timer rather than orphaning it.
    cancelRetry();

    retryTimeout = setTimeout(() => {
      retryTimeout = undefined;
      void reload();
    }, jittered);
  };

  // Fetch the most recent data from the server and update the ref.
  const reload = async (): Promise<void> => {
    cancelRetry();
    const fetchApiResult = await fetcher();

    if (!fetchApiResult.ok && fetchApiResult.code === "offline") {
      // We never reached the server. Don't mistake this for a 404 that means
      // we've switched environments.
      //
      // We don't schedule a retry; retrying is only for waiting for the edge
      // cache to repopulate. Reset the retry count.
      retryCount = 0;

      if (result.value.status === "pending") {
        // Nothing was cached, so there is nothing to show. Say so, rather than
        // leaving the view to spin on `"pending"` forever.
        result.value = { status: "error", code: "offline" };
      }

      return;
    }

    if (!fetchApiResult.ok && fetchApiResult.code === "outdated") {
      // This build of the client understands the shape of the data in the
      // local storage, but will not understand the shape of the data coming
      // from the API. So, we do not attempt a refetch until we have registered
      // the new service worker.
      retryCount = 0;
      updateRequired.value = true;

      if (result.value.status === "pending") {
        // Nothing cached to fall back on, so there is nothing to show.
        result.value = { status: "error", code: "outdated" };
      }

      return;
    }

    const fetchResult: FetchResult<T> = fetchApiResult.ok
      ? { status: "success", value: fetchApiResult.value }
      : { status: "error", code: fetchApiResult.code };

    if (
      envContext.mode === "custom" &&
      fetchResult.status === "error" &&
      fetchResult.code === 404
    ) {
      // When using a custom domain, the env ID is baked into the page by the
      // client worker. If it's changed server-side, we need to reload the page.
      // Whether the old env ID is now an alias makes no difference.
      if (!(await reloadIfAppShellStale())) {
        result.value = { status: "error", code: fetchResult.code };
      }
    } else if (fetchResult.status === "error" && fetchResult.code === 404) {
      // If the API request returned a 404, that may mean the environment ID
      // has changed. Check if the current environment ID is an alias, in which
      // case we need to redirect.
      const aliasResult = await api.getAlias(instance.value);

      if (aliasResult.ok) {
        const currentStoredValue = getItem<S>(key);

        if (
          currentStoredValue !== undefined &&
          // Only relabel cache items that belong to the requested environment.
          // Anything else is another con's offline cache, which we hold onto
          // until something replaces it.
          currentStoredValue.instance === instance.value &&
          currentStoredValue.instance !== aliasResult.value
        ) {
          // Update the stored instance ID to the new environment ID.
          currentStoredValue.instance = aliasResult.value;
          setItem(key, currentStoredValue);
        }

        await router.push({
          name: route.name as string,
          params: {
            ...route.params,
            envId: aliasResult.value,
          },
          query: route.query,
        });
      } else {
        // This environment ID is not a valid alias; it just doesn't exist.
        result.value = { status: "error", code: fetchResult.code };
      }
    } else if (fetchResult.status === "success") {
      setResultIfModified(result, fetchResult.value, toCache);

      // We use the browser local storage to cut down on the initial page load
      // time and to allow the app to function offline.
      //
      // Because the browser gives us limited storage space per origin, and
      // because users are unlikely to be attending multiple cons
      // simultaneously, we only cache the data for one environment at a time.

      const storedValue: StoredValue<S> = {
        instance: instance.value,
        fetched_at: Date.now(),
        value: toCache(fetchResult.value),
      };

      setItem(key, storedValue);

      // The server classifies how current the data is; we decide our own retry
      // schedule from that. Only `"stale"` means fresher data is on its way.
      // `"backoff"` means upstream has been failing and refreshes are in
      // cooldown, so there is nothing to come back for, and retrying would only
      // add to the load that's keeping it down.
      if (fetchApiResult.ok && fetchApiResult.freshness === "stale") {
        scheduleRetry();
      } else {
        retryCount = 0;
      }
    } else if (result.value.status === "pending") {
      // If the API request succeeded previously, we can just keep displaying
      // the data that's currently cached.
      //
      // If the API request never succeeded in the first place, then we should
      // show an error, because we have nothing else to show the user.
      result.value = { status: "error", code: fetchResult.code };
    }
  };

  const invalidate = () => {
    setStoredFetchedAt(key, 0);
  };

  onMounted(() => {
    watch(
      instance,
      () => {
        cancelRetry();
        retryCount = 0;

        const storedValue = getItem<S>(key);

        if (!storedValue || storedValue.instance !== instance.value) {
          if (shouldFetch()) {
            void reload();
          } else {
            result.value = { status: "pending" };
          }
          return;
        }

        let value;

        try {
          value = fromCache(storedValue.value);
        } catch {
          // The current build of the client does not recognize the shape of
          // the data in the local storage.
          if (shouldFetch()) {
            void reload();
          } else {
            result.value = { status: "pending" };
          }
          return;
        }

        setResultIfModified(result, value, toCache);

        // Once the cached data has been loaded, refetch the latest data in the
        // background, but only when it is relevant for the current route.
        if (shouldFetch()) {
          void reload();
        }
      },
      { immediate: true },
    );
  });

  return { key, reload, invalidate };
};

type DataSource<T> = (
  envId: MaybeRefOrGetter<string>,
  fetchPolicy: FetchPolicy,
) => {
  // The key this data is stored under in the local storage.
  key: string;
  data: T;
  status: Readonly<Ref<FetchStatus>>;
  reload: () => Promise<void>;
  invalidate: () => void;
};

interface StoredEvent {
  id: string;
  name: string;
  summary?: string;
  description?: string;
  start_time: string;
  end_time?: string;
  location?: {
    id: string;
    name: string;
  };
  people: Array<{
    id: string;
    name: string;
  }>;
  category?: {
    id: string;
    name: string;
  };
  tags: Array<{
    id: string;
    name: string;
  }>;
}

const eventsRef = shallowRef<FetchResult<Array<Event>>>({ status: "pending" });

const useRemoteEvents: DataSource<Readonly<Ref<Array<DeepReadonly<Event>>>>> = (
  envId: MaybeRefOrGetter<string>,
  fetchPolicy: FetchPolicy,
) => {
  const { key, reload, invalidate } = useRemoteDataInner<Array<Event>, Array<StoredEvent>>({
    key: "events",
    instance: toRef(envId),
    fetchPolicy,
    result: eventsRef,
    fetcher: () => api.getEvents(toValue(envId)),
    toCache: (data) =>
      data.map((event) => ({
        id: event.id,
        name: event.name,
        summary: event.summary,
        description: event.description,
        start_time: event.startTime.toISOString(),
        end_time: event.endTime ? event.endTime.toISOString() : undefined,
        location: event.location,
        people: event.people,
        category: event.category,
        tags: event.tags,
      })),
    fromCache: (data) =>
      data.map((event) => ({
        id: event.id,
        name: event.name,
        summary: event.summary,
        description: event.description,
        startTime: new Date(event.start_time),
        endTime: event.end_time ? new Date(event.end_time) : undefined,
        location: event.location,
        people: event.people,
        category: event.category,
        tags: event.tags,
      })),
  });

  return {
    key,
    reload,
    invalidate,
    status: unwrapFetchStatus(eventsRef),
    data: unwrapFetchArray(eventsRef),
  };
};

interface StoredPerson {
  id: string;
  name: string;
  bio?: string;
}

const peopleRef = shallowRef<FetchResult<Array<Person>>>({ status: "pending" });

const useRemotePeople: DataSource<Readonly<Ref<Array<DeepReadonly<Person>>>>> = (
  envId: MaybeRefOrGetter<string>,
  fetchPolicy: FetchPolicy,
) => {
  const { key, reload, invalidate } = useRemoteDataInner<Array<Person>, Array<StoredPerson>>({
    key: "people",
    instance: toRef(envId),
    fetchPolicy,
    result: peopleRef,
    fetcher: () => api.getPeople(toValue(envId)),
    toCache: (data) =>
      data.map((person) => ({
        id: person.id,
        name: person.name,
        bio: person.bio,
      })),
    fromCache: (data) =>
      data.map((person) => ({
        id: person.id,
        name: person.name,
        bio: person.bio,
      })),
  });

  return {
    key,
    reload,
    invalidate,
    status: unwrapFetchStatus(peopleRef),
    data: unwrapFetchArray(peopleRef),
  };
};

interface StoredLocation {
  id: string;
  name: string;
  description?: string;
  map_link?: string;
}

const locationsRef = shallowRef<FetchResult<Array<Location>>>({ status: "pending" });

const useRemoteLocations: DataSource<Readonly<Ref<Array<DeepReadonly<Location>>>>> = (
  envId: MaybeRefOrGetter<string>,
  fetchPolicy: FetchPolicy,
) => {
  const { key, reload, invalidate } = useRemoteDataInner<Array<Location>, Array<StoredLocation>>({
    key: "locations",
    instance: toRef(envId),
    fetchPolicy,
    result: locationsRef,
    fetcher: () => api.getLocations(toValue(envId)),
    toCache: (data) =>
      data.map((location) => ({
        id: location.id,
        name: location.name,
        description: location.description,
        map_link: location.mapLink,
      })),
    fromCache: (data) =>
      data.map((location) => ({
        id: location.id,
        name: location.name,
        description: location.description,
        mapLink: location.map_link,
      })),
  });

  return {
    key,
    reload,
    invalidate,
    status: unwrapFetchStatus(locationsRef),
    data: unwrapFetchArray(locationsRef),
  };
};

interface StoredInfo {
  name?: string;
  description?: string;
  website_url?: string;
  links: Array<{
    name: string;
    url: string;
  }>;
  files: Array<{
    id: string;
    name: string;
    media_type: string;
  }>;
}

const infoRef = shallowRef<FetchResult<Info>>({ status: "pending" });

const useRemoteInfo: DataSource<Readonly<Ref<Info | undefined>>> = (
  envId: MaybeRefOrGetter<string>,
  fetchPolicy: FetchPolicy,
) => {
  const { key, reload, invalidate } = useRemoteDataInner<Info, StoredInfo>({
    key: "info",
    instance: toRef(envId),
    fetchPolicy,
    result: infoRef,
    fetcher: () => api.getInfo(toValue(envId)),
    toCache: (data) => ({
      name: data.name,
      description: data.description,
      website_url: data.websiteUrl,
      links: data.links.map((link) => ({ name: link.name, url: link.url })),
      files: data.files.map((file) => ({
        id: file.id,
        name: file.name,
        media_type: file.mediaType,
      })),
    }),
    fromCache: (data) => ({
      name: data.name,
      description: data.description,
      websiteUrl: data.website_url,
      links: data.links.map((link) => ({ name: link.name, url: link.url })),
      files: data.files.map((file) => ({
        id: file.id,
        name: file.name,
        mediaType: file.media_type,
      })),
    }),
  });

  return {
    key,
    reload,
    invalidate,
    status: unwrapFetchStatus(infoRef),
    data: unwrapFetchValue(infoRef),
  };
};

interface StoredPage {
  id: string;
  title: string;
  body: string;
  files: Array<{
    id: string;
    name: string;
    media_type: string;
  }>;
}

const pagesRef = shallowRef<FetchResult<Array<Page>>>({ status: "pending" });

const useRemotePages: DataSource<Readonly<Ref<Array<DeepReadonly<Page>>>>> = (
  envId: MaybeRefOrGetter<string>,
  fetchPolicy: FetchPolicy,
) => {
  const { key, reload, invalidate } = useRemoteDataInner<Array<Page>, Array<StoredPage>>({
    key: "pages",
    instance: toRef(envId),
    fetchPolicy,
    result: pagesRef,
    fetcher: () => api.getPages(toValue(envId)),
    toCache: (data) =>
      data.map((page) => ({
        id: page.id,
        title: page.title,
        body: page.body,
        files: page.files.map((file) => ({
          id: file.id,
          name: file.name,
          media_type: file.mediaType,
        })),
      })),
    fromCache: (data) =>
      data.map((page) => ({
        id: page.id,
        title: page.title,
        body: page.body,
        files: page.files.map((file) => ({
          id: file.id,
          name: file.name,
          mediaType: file.media_type,
        })),
      })),
  });

  return {
    key,
    reload,
    invalidate,
    status: unwrapFetchStatus(pagesRef),
    data: unwrapFetchArray(pagesRef),
  };
};

interface StoredAnnouncement {
  id: string;
  title: string;
  body: string;
  attachments: Array<{
    id: string;
    name: string;
    media_type: string;
  }>;
  created_at: string;
  updated_at: string | null;
}

const announcementsRef = shallowRef<FetchResult<Array<Announcement>>>({ status: "pending" });

const useRemoteAnnouncements: DataSource<Readonly<Ref<Array<DeepReadonly<Announcement>>>>> = (
  envId: MaybeRefOrGetter<string>,
  fetchPolicy: FetchPolicy,
) => {
  const { key, reload, invalidate } = useRemoteDataInner<
    Array<Announcement>,
    Array<StoredAnnouncement>
  >({
    key: "announcements",
    instance: toRef(envId),
    fetchPolicy,
    result: announcementsRef,
    fetcher: () => api.getAnnouncements(toValue(envId)),
    toCache: (data) =>
      data.map((announcement) => ({
        id: announcement.id,
        title: announcement.title,
        body: announcement.body,
        attachments: announcement.attachments.map((attachment) => ({
          id: attachment.id,
          name: attachment.name,
          media_type: attachment.mediaType,
        })),
        created_at: announcement.createdAt.toISOString(),
        updated_at: announcement.updatedAt?.toISOString() ?? null,
      })),
    fromCache: (data) =>
      data.map((announcement) => ({
        id: announcement.id,
        title: announcement.title,
        body: announcement.body,
        attachments: announcement.attachments.map((attachment) => ({
          id: attachment.id,
          name: attachment.name,
          mediaType: attachment.media_type,
        })),
        createdAt: new Date(announcement.created_at),
        updatedAt: announcement.updated_at ? new Date(announcement.updated_at) : undefined,
      })),
  });

  return {
    key,
    reload,
    invalidate,
    status: unwrapFetchStatus(announcementsRef),
    data: unwrapFetchArray(announcementsRef),
  };
};

interface StoredVendor {
  id: string;
  name: string;
  summary?: string;
  description?: string;
  website_url?: string;
  page?: {
    id: string;
    title: string;
  };
}

const vendorsRef = shallowRef<FetchResult<Array<Vendor>>>({ status: "pending" });

const useRemoteVendors: DataSource<Readonly<Ref<Array<DeepReadonly<Vendor>>>>> = (
  envId: MaybeRefOrGetter<string>,
  fetchPolicy: FetchPolicy,
) => {
  const { key, reload, invalidate } = useRemoteDataInner<Array<Vendor>, Array<StoredVendor>>({
    key: "vendors",
    instance: toRef(envId),
    fetchPolicy,
    result: vendorsRef,
    fetcher: () => api.getVendors(toValue(envId)),
    toCache: (data) =>
      data.map((vendor) => ({
        id: vendor.id,
        name: vendor.name,
        summary: vendor.summary,
        description: vendor.description,
        website_url: vendor.websiteUrl,
        page: vendor.page,
      })),
    fromCache: (data) =>
      data.map((vendor) => ({
        id: vendor.id,
        name: vendor.name,
        summary: vendor.summary,
        description: vendor.description,
        websiteUrl: vendor.website_url,
        page: vendor.page,
      })),
  });

  return {
    key,
    reload,
    invalidate,
    status: unwrapFetchStatus(vendorsRef),
    data: unwrapFetchArray(vendorsRef),
  };
};

interface StoredVendorPage {
  id: string;
  title: string;
  description?: string;
}

const vendorPagesRef = shallowRef<FetchResult<Array<VendorPage>>>({ status: "pending" });

const useRemoteVendorPages: DataSource<Readonly<Ref<Array<DeepReadonly<VendorPage>>>>> = (
  envId: MaybeRefOrGetter<string>,
  fetchPolicy: FetchPolicy,
) => {
  const { key, reload, invalidate } = useRemoteDataInner<
    Array<VendorPage>,
    Array<StoredVendorPage>
  >({
    key: "vendor-pages",
    instance: toRef(envId),
    fetchPolicy,
    result: vendorPagesRef,
    fetcher: () => api.getVendorPages(toValue(envId)),
    toCache: (data) =>
      data.map((vendorPage) => ({
        id: vendorPage.id,
        title: vendorPage.title,
        description: vendorPage.description,
      })),
    fromCache: (data) =>
      data.map((vendorPage) => ({
        id: vendorPage.id,
        title: vendorPage.title,
        description: vendorPage.description,
      })),
  });

  return {
    key,
    reload,
    invalidate,
    status: unwrapFetchStatus(vendorPagesRef),
    data: unwrapFetchArray(vendorPagesRef),
  };
};

interface StoredConfig {
  timezone?: string;
  day_cutoff_time?: string;
  local_cache_max_age?: number;
  hide_announcements?: boolean;
  use_feedback?: boolean;
  feedback_icon?: string;
  feedback_title?: string;
  feedback_detail?: string;
  feedback_url?: string;
  use_schedule_sharing?: boolean;
  use_calendar_export?: boolean;
  use_schedule_sync?: boolean;
  use_push_notifications?: boolean;
  use_map_link?: boolean;
  use_vendor_pages?: boolean;
}

const configRef = shallowRef<FetchResult<Config>>({ status: "pending" });

const useRemoteConfig: DataSource<Readonly<Ref<Config | undefined>>> = (
  envId: MaybeRefOrGetter<string>,
  fetchPolicy: FetchPolicy,
) => {
  const route = useRoute();
  const router = useRouter();

  // The client worker normally redirects aliases to the canonical env ID before
  // the app loads. This covers the case where it couldn't, because the API was
  // slow or the service worker served a cached app shell. Otherwise, we'd store
  // the user's stars and such under the alias.
  //
  // On a custom domain, the env ID comes from the page rather than the URL, so
  // being on an alias means we have an outdated copy of the page.
  const fetchConfig = async (): Promise<ApiResult<Config>> => {
    const requestedEnvId = toValue(envId);
    const result = await api.getConfig(requestedEnvId);
    const canonicalEnvId = result.ok ? result.value.canonicalEnvId : undefined;

    if (
      canonicalEnvId !== undefined &&
      canonicalEnvId !== requestedEnvId &&
      // The user may have navigated elsewhere in the meantime.
      toValue(envId) === requestedEnvId
    ) {
      if (envContext.mode === "custom") {
        void reloadIfAppShellStale();
      } else {
        void router.replace({
          name: route.name as string,
          params: { ...route.params, envId: canonicalEnvId },
          query: route.query,
        });
      }
    }

    return result;
  };

  const { key, reload, invalidate } = useRemoteDataInner<Config, StoredConfig>({
    key: "config",
    instance: toRef(envId),
    fetchPolicy,
    result: configRef,
    fetcher: fetchConfig,
    toCache: (data) => ({
      timezone: data.timezone,
      day_cutoff_time: data.dayCutoffTime,
      local_cache_max_age: data.localCacheMaxAge,
      hide_announcements: data.hideAnnouncements,
      use_feedback: data.useFeedback,
      feedback_icon: data.feedbackIcon,
      feedback_title: data.feedbackTitle,
      feedback_detail: data.feedbackDetail,
      feedback_url: data.feedbackUrl,
      use_schedule_sharing: data.useScheduleSharing,
      use_calendar_export: data.useCalendarExport,
      use_schedule_sync: data.useScheduleSync,
      use_push_notifications: data.usePushNotifications,
      use_map_link: data.useMapLink,
      use_vendor_pages: data.useVendorPages,
    }),
    fromCache: (data) => ({
      timezone: data.timezone,
      dayCutoffTime: data.day_cutoff_time,
      localCacheMaxAge: data.local_cache_max_age,
      hideAnnouncements: data.hide_announcements,
      useFeedback: data.use_feedback,
      feedbackIcon: data.feedback_icon,
      feedbackTitle: data.feedback_title,
      feedbackDetail: data.feedback_detail,
      feedbackUrl: data.feedback_url,
      useScheduleSharing: data.use_schedule_sharing,
      useCalendarExport: data.use_calendar_export,
      useScheduleSync: data.use_schedule_sync,
      usePushNotifications: data.use_push_notifications,
      useMapLink: data.use_map_link,
      useVendorPages: data.use_vendor_pages,
    }),
  });

  return {
    key,
    reload,
    invalidate,
    data: unwrapFetchValue(configRef),
    status: unwrapFetchStatus(configRef),
  };
};

const dataSources = {
  events: useRemoteEvents,
  people: useRemotePeople,
  locations: useRemoteLocations,
  info: useRemoteInfo,
  pages: useRemotePages,
  announcements: useRemoteAnnouncements,
  vendors: useRemoteVendors,
  vendorPages: useRemoteVendorPages,
  config: useRemoteConfig,
} as const;

// When each API endpoint is refetched from the server—either on every route,
// or only on specific ones.
//
// The "global" routes provide information that's necessary for every page in
// the app:
//
// - `info` contains the app title that appears in the header.
// - `announcements` is necessary to keep the unread announcements count up to
//   date.
// - `config` is necessary for gating certain features.
// - `vendorPages` is necessary because each vendor page is listed in the main
//   menu.
const FETCH_POLICIES: Record<keyof typeof dataSources, FetchPolicy> = {
  events: ["schedule", "event"],
  people: ["event"],
  locations: ["event"],
  info: "global",
  pages: ["info", "page"],
  announcements: "global",
  vendors: ["vendor-page", "vendor"],
  vendorPages: "global",
  config: "global",
};

// Prioritize top-level files, then page attachments, then announcement
// attachments until we hit the cap.
const cachedFileIds = (): Array<string> => {
  const ids: Array<string> = [];

  if (infoRef.value.status === "success") {
    ids.push(...infoRef.value.value.files.map((file) => file.id));
  }

  if (pagesRef.value.status === "success") {
    ids.push(...pagesRef.value.value.flatMap((page) => page.files.map((file) => file.id)));
  }

  if (announcementsRef.value.status === "success") {
    ids.push(
      ...announcementsRef.value.value.flatMap((announcement) =>
        announcement.attachments.map((file) => file.id),
      ),
    );
  }

  return [...new Set(ids)].slice(0, Number(import.meta.env.VITE_MAX_PREFETCHED_FILES));
};

type CombinedDataSource = () => {
  data: {
    [K in keyof typeof dataSources]: ReturnType<(typeof dataSources)[K]>["data"];
  };
  status: {
    [K in keyof typeof dataSources]: ReturnType<(typeof dataSources)[K]>["status"];
  };
  reload: {
    [K in keyof typeof dataSources]: ReturnType<(typeof dataSources)[K]>["reload"];
  };
  reloadAll: () => Promise<void>;
  invalidate: () => void;
  updateRequired: Readonly<Ref<boolean>>;
};

// We fetch all the data for the current route from the server eagerly on
// component mount and when `reload()` is called. This allows the app works
// offline.
const useRemoteData: CombinedDataSource = () => {
  const route = useRoute();
  const envId = useEnvId();

  const routeName = () => route.name as string | undefined;
  const appPath = useAppPath();

  const dataSourceResponses = Object.fromEntries(
    Object.entries(dataSources).map(([key, ds]) => [
      key,
      ds(envId, FETCH_POLICIES[key as keyof typeof dataSources]),
    ]),
  );

  const scheduleSync = useScheduleSync();

  // Refresh only from the API endpoints the current route uses. This is used
  // by the manual refresh button. We also pull the device's latest schedule
  // from the server alongside the rest of the data.
  const reloadAll = async () => {
    // In the background (this is deliberately not awaited), we also refresh
    // the local cache for data not relevant to the current route. This happens
    // on a cooldown, to make sure we can balance the local cache always being
    // reasonably up to date with the client not making unnecessary API
    // requests.
    void refetchForLocalCache();

    await Promise.all([
      ...Object.entries(dataSourceResponses)
        .filter(([key]) =>
          matchesRoute(FETCH_POLICIES[key as keyof typeof dataSources], routeName()),
        )
        .map(([, ds]) => ds.reload()),
      scheduleSync.pullSchedule(),
    ]);
  };

  // Mark all cached data stale, without discarding any of it.
  const invalidate = () => {
    for (const ds of Object.values(dataSourceResponses)) {
      ds.invalidate();
    }
  };

  const localCacheMaxAge = computed(
    () =>
      (configRef.value.status === "success" ? configRef.value.value.localCacheMaxAge : undefined) ??
      Number(import.meta.env.VITE_DEFAULT_LOCAL_CACHE_MAX_AGE_MS),
  );

  // The client only fetches the data the current page needs, leaving the rest
  // of the offline cache to go stale. This function refreshes any data that
  // has aged past `local_cache_max_age`.
  const refetchForLocalCache = async () => {
    if (!navigator.onLine) return;

    const maxAge = localCacheMaxAge.value;
    const now = Date.now();
    const reloads: Array<Promise<void>> = [];

    for (const [key, ds] of Object.entries(dataSourceResponses)) {
      // The current page's own endpoints are already being fetched by whatever
      // brought us here, and would otherwise be requested twice.
      if (matchesRoute(FETCH_POLICIES[key as keyof typeof dataSources], routeName())) continue;

      const stored = getItem<unknown>(ds.key);

      const isFresh =
        stored !== undefined &&
        stored.instance === envId.value &&
        now - (stored.fetched_at ?? 0) < maxAge;

      if (!isFresh) {
        reloads.push(ds.reload());
      }
    }

    await Promise.all(reloads);

    await prefetchFiles(cachedFileIds().map((id) => appPath(`files/${id}`)));
  };

  onMounted(() => {
    // Refetching data for the purpose of updating the local cache is lower
    // priority than fetching data for the current route, which the per-source
    // mount watchers are already fetching by this point.
    void nextTick(() => {
      onIdle(() => void refetchForLocalCache());
    });
  });

  return {
    reloadAll: reloadAll,
    invalidate,
    updateRequired,
    reload: Object.fromEntries(
      Object.entries(dataSourceResponses).map(([key, ds]) => [key, ds.reload]),
    ) as ReturnType<CombinedDataSource>["reload"],
    status: Object.fromEntries(
      Object.entries(dataSourceResponses).map(([key, ds]) => [key, ds.status]),
    ) as ReturnType<CombinedDataSource>["status"],
    data: Object.fromEntries(
      Object.entries(dataSourceResponses).map(([key, ds]) => [key, ds.data]),
    ) as ReturnType<CombinedDataSource>["data"],
  };
};

const remoteDataKey = Symbol("data");

let appSetupDone = false;

// The data sources of the view that mounted most recently. Listeners set up
// once per app load go through this rather than holding on to whichever view
// happened to be mounted when they were registered. That view's retries stop
// once it unmounts, so a stale answer to a reload made through it would never
// be followed up.
let currentRemoteData: ReturnType<CombinedDataSource> | undefined;

export const provideRemoteData = () => {
  const remoteData = useRemoteData();
  provide(remoteDataKey, remoteData);
  currentRemoteData = remoteData;

  // Pull the device's synced schedule once on app load (or push it, if it
  // hasn't reached the server yet), mirroring how the rest of the data is fetched eagerly on mount.
  void useScheduleSync().pullSchedule();

  if (appSetupDone) return;
  appSetupDone = true;

  // Request persistent storage so the browser doesn't evict our local storage
  // and service worker caches.
  const storage = navigator.storage as StorageManager | undefined;
  if (window.isSecureContext && typeof storage?.persist === "function") {
    // A rejection here just means we didn't get the grant, which is survivable.
    void storage.persist().catch(() => undefined);
  }

  // Make sure the app shell is cached during the user's first visit, before
  // the service worker has a chance to intercept the request and cache it.
  onIdle(() => void cacheAppShell());

  // When the service worker receives a push for a new announcement, it
  // messages us to refetch the announcements list.
  if ("serviceWorker" in navigator) {
    navigator.serviceWorker.addEventListener("message", (event) => {
      if ((event.data as { type?: string } | undefined)?.type === "announcement") {
        void currentRemoteData?.reload.announcements();
      }
    });
  }
};

const injectRemoteData = () => {
  const data = inject<ReturnType<CombinedDataSource>>(remoteDataKey);

  if (!data) {
    throw new Error("Views must be wrapped in a <AppRoot></AppRoot>.");
  }

  return data;
};

export default injectRemoteData;
