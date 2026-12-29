import { encodeBase64 } from "@/utils/encoding";
import { clearStoredPassword, getStoredPassword, requirePassword } from "@/utils/password";

interface RawEvent {
  id: string;
  name: string;
  summary: string | null;
  description: string | null;
  start_time: string;
  end_time: string | null;
  location: {
    id: string;
    name: string;
  } | null;
  people: Array<{
    id: string;
    name: string;
  }>;
  category: {
    id: string;
    name: string;
  } | null;
  tags: Array<{
    id: string;
    name: string;
  }>;
}

interface RawPerson {
  id: string;
  name: string;
  bio: string | null;
}

interface RawLocation {
  id: string;
  name: string;
  description: string | null;
  map_link: string | null;
}

interface RawInfo {
  name: string | null;
  description: string | null;
  website_url: string | null;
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

interface RawPage {
  id: string;
  title: string;
  body: string;
  files: Array<{
    id: string;
    name: string;
    media_type: string;
  }>;
}

interface RawAnnouncement {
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

interface RawVendor {
  id: string;
  name: string;
  summary: string | null;
  description: string | null;
  website_url: string | null;
  page: {
    id: string;
    title: string;
  } | null;
}

interface RawVendorPage {
  id: string;
  title: string;
  description: string | null;
}

interface RawAlias {
  env_id: string;
}

interface RawConfig {
  // Absent on responses from a server predating this field.
  env_id?: string;
  timezone: string | null;
  day_cutoff_time: string | null;
  local_cache_max_age: number | null;
  hide_announcements: boolean | null;
  use_feedback: boolean | null;
  feedback_icon: string | null;
  feedback_title: string | null;
  feedback_detail: string | null;
  feedback_url: string | null;
  use_schedule_sharing: boolean | null;
  use_calendar_export: boolean | null;
  use_schedule_sync: boolean | null;
  use_push_notifications: boolean | null;
  use_map_link: boolean | null;
  use_vendor_pages: boolean | null;
}

// How current the data the server sent us is, and what we should do about it.
//
// The server classifies the upstream condition; we decide our own retry
// schedule from it. `"backoff"` means NocoDB has been failing and refreshes are
// in cooldown, so retrying would only add to the load keeping it down — there
// is no fresher data coming until that cooldown expires.
//
// Absent on responses from a server older than this client, in which case we
// treat the data as fresh and simply don't auto-refresh.
export type Freshness = "fresh" | "stale" | "backoff";

// The API schema version this build of the client understands. The server
// sends this schema version with every API response.
//
// Because new builds of the server affect everyone immediately, but new builds
// of the client only affect clients when they refresh the page and register
// the new service worker, we need some way of tracking the discrepancy.
const SCHEMA_VERSION = 2;

interface Envelope<T> {
  // Absent on responses from a server predating this field, which are
  // implicitly version 1.
  schema_version?: number;
  freshness?: Freshness;
  value: T;
}

const isReadable = (envelope: Envelope<unknown>): boolean =>
  (envelope.schema_version ?? 1) === SCHEMA_VERSION;

export interface EventPerson {
  id: string;
  name: string;
}

export interface EventLocation {
  id: string;
  name: string;
}

export interface EventCategory {
  id: string;
  name: string;
}

export interface EventTag {
  id: string;
  name: string;
}

export interface Person {
  id: string;
  name: string;
  bio?: string;
}

export interface Location {
  id: string;
  name: string;
  description?: string;
  mapLink?: string;
}

export interface Event {
  id: string;
  name: string;
  summary?: string;
  description?: string;
  startTime: Date;
  endTime?: Date;
  location?: EventLocation;
  people: Array<EventPerson>;
  category?: EventCategory;
  tags: Array<EventTag>;
}

export interface Link {
  name: string;
  url: string;
}

export interface File {
  id: string;
  name: string;
  mediaType: string;
}

export interface Page {
  id: string;
  title: string;
  body: string;
  files: Array<File>;
}

export interface Announcement {
  id: string;
  title: string;
  body: string;
  attachments: Array<File>;
  createdAt: Date;
  updatedAt?: Date;
}

export interface File {
  id: string;
  name: string;
  mediaType: string;
}

export interface VendorPageRef {
  id: string;
  title: string;
}

export interface Vendor {
  id: string;
  name: string;
  summary?: string;
  description?: string;
  websiteUrl?: string;
  page?: VendorPageRef;
}

export interface VendorPage {
  id: string;
  title: string;
  description?: string;
}

export interface Info {
  name?: string;
  description?: string;
  websiteUrl?: string;
  links: Array<Link>;
  files: Array<File>;
}

export interface Config {
  // The canonical env ID, which differs from the requested one if that was an
  // alias.
  canonicalEnvId?: string;
  timezone?: string;
  dayCutoffTime?: string;
  localCacheMaxAge?: number;
  hideAnnouncements?: boolean;
  useFeedback?: boolean;
  feedbackIcon?: string;
  feedbackTitle?: string;
  feedbackDetail?: string;
  feedbackUrl?: string;
  useScheduleSharing?: boolean;
  useCalendarExport?: boolean;
  useScheduleSync?: boolean;
  usePushNotifications?: boolean;
  useMapLink?: boolean;
  useVendorPages?: boolean;
}

const isOk = (response: Response): boolean => response.ok;

// `fetch` rejects rather than resolving with `ok: false` when the network is
// unreachable, which is the normal offline case. Swallow the rejection here so
// callers can distinguish the offline case from the error case.
const safeFetch = async (input: string, init?: RequestInit): Promise<Response | undefined> => {
  try {
    return await fetch(input, init);
  } catch {
    return undefined;
  }
};

const withPassword = (init: RequestInit | undefined, password: string | undefined): RequestInit => {
  if (password === undefined) return init ?? {};

  const headers = new Headers(init?.headers);
  headers.set("Authorization", `Bearer ${encodeBase64(password)}`);

  return { ...init, headers };
};

// Fetch an endpoint that requires the app password, when the environment has
// one. We only send the `Authorization` header when we have a password stored;
// see the note below on preflights.
//
// When the server rejects the request, we forget the stored password and flag
// the environment so the user is prompted for it again.
const protectedFetch = async (
  envId: string,
  input: string,
  init?: RequestInit,
): Promise<Response | undefined> => {
  const password = getStoredPassword(envId);

  const response = await safeFetch(input, withPassword(init, password));

  if (response?.status === 401) {
    // Requests can overlap with the user entering a new password. Only clear
    // the password this request actually sent, so a late rejection of the old
    // password doesn't throw away the new one.
    if (password !== undefined && getStoredPassword(envId) === password) {
      clearStoredPassword(envId);
    }

    if (getStoredPassword(envId) === undefined) {
      requirePassword(envId);
    }
  }

  return response;
};

// The server answers conditional requests with a 304 Not Modified, but we
// deliberately don't pass `If-None-Match` ourselves. Because the server sends
// `Cache-Control: no-cache`, the browser will reply with `If-None-Match`
// implicitly on its own. This is important, because sending `If-None-Match`
// ourselves would force every one of those GET requests to be preflighted,
// ignoring the CORS cache and the `Access-Control-Max-Age` the server sends.
// This is not a problem when we rely on the browser to do the conditional
// request for us.
//
// The same goes for the `Authorization` header, which is why we only send it
// for password-protected environments. There, the preflight is unavoidable,
// but the browser caches it for `Access-Control-Max-Age`.

export type ApiResult<T> =
  | {
      ok: true;
      value: T;
      freshness?: Freshness;
    }
  | {
      ok: false;
      // `outdated` means the API schema version sent by the server and the API
      // schema version understood by this build of the client disagree.
      code: number | "offline" | "outdated";
    };

// TODO: Implement pagination instead of fetching all events at once. This
// should be fairly effective, since the user will only see the first day of
// the schedule on first page load.
//
// It's important that we still fetch all events eagerly, rather than lazily
// paginating as the user tabs through the schedule. This is necessary so the
// app works offline.
const getEvents = async (envId: string): Promise<ApiResult<Array<Event>>> => {
  const response = await protectedFetch(
    envId,
    `https://${import.meta.env.VITE_API_HOST as string}/apps/${envId}/events`,
  );

  if (response === undefined) {
    return { ok: false, code: "offline" };
  }

  if (!isOk(response)) {
    return { ok: false, code: response.status };
  }

  const rawEvents: Envelope<{ events: Array<RawEvent> }> = await response.json();

  if (!isReadable(rawEvents)) {
    return { ok: false, code: "outdated" };
  }

  const events: Array<Event> = rawEvents.value.events.map((event) => ({
    id: event.id,
    name: event.name,
    summary: event.summary ?? undefined,
    description: event.description ?? undefined,
    startTime: new Date(event.start_time),
    endTime: event.end_time ? new Date(event.end_time) : undefined,
    location: event.location ?? undefined,
    people: event.people,
    category: event.category ?? undefined,
    tags: event.tags,
  }));

  return {
    ok: true,
    value: events,
    freshness: rawEvents.freshness,
  };
};

const getPeople = async (envId: string): Promise<ApiResult<Array<Person>>> => {
  const response = await protectedFetch(
    envId,
    `https://${import.meta.env.VITE_API_HOST as string}/apps/${envId}/people`,
  );

  if (response === undefined) {
    return { ok: false, code: "offline" };
  }

  if (!isOk(response)) {
    return { ok: false, code: response.status };
  }

  const rawPeople: Envelope<{ people: Array<RawPerson> }> = await response.json();

  if (!isReadable(rawPeople)) {
    return { ok: false, code: "outdated" };
  }

  const people: Array<Person> = rawPeople.value.people.map((person) => ({
    id: person.id,
    name: person.name,
    bio: person.bio ?? undefined,
  }));

  return {
    ok: true,
    value: people,
    freshness: rawPeople.freshness,
  };
};

const getLocations = async (envId: string): Promise<ApiResult<Array<Location>>> => {
  const response = await protectedFetch(
    envId,
    `https://${import.meta.env.VITE_API_HOST as string}/apps/${envId}/locations`,
  );

  if (response === undefined) {
    return { ok: false, code: "offline" };
  }

  if (!isOk(response)) {
    return { ok: false, code: response.status };
  }

  const rawLocations: Envelope<{ locations: Array<RawLocation> }> = await response.json();

  if (!isReadable(rawLocations)) {
    return { ok: false, code: "outdated" };
  }

  const locations: Array<Location> = rawLocations.value.locations.map((location) => ({
    id: location.id,
    name: location.name,
    description: location.description ?? undefined,
    mapLink: location.map_link ?? undefined,
  }));

  return {
    ok: true,
    value: locations,
    freshness: rawLocations.freshness,
  };
};

const getInfo = async (envId: string): Promise<ApiResult<Info>> => {
  const response = await protectedFetch(
    envId,
    `https://${import.meta.env.VITE_API_HOST as string}/apps/${envId}/info`,
  );

  if (response === undefined) {
    return { ok: false, code: "offline" };
  }

  if (!isOk(response)) {
    return { ok: false, code: response.status };
  }

  const rawInfo: Envelope<RawInfo> = await response.json();

  if (!isReadable(rawInfo)) {
    return { ok: false, code: "outdated" };
  }

  const info: Info = {
    name: rawInfo.value.name ?? undefined,
    description: rawInfo.value.description ?? undefined,
    websiteUrl: rawInfo.value.website_url ?? undefined,
    links: rawInfo.value.links.map((link) => ({
      name: link.name,
      url: link.url,
    })),
    files: rawInfo.value.files.map((file) => ({
      id: file.id,
      name: file.name,
      mediaType: file.media_type,
    })),
  };

  return {
    ok: true,
    value: info,
    freshness: rawInfo.freshness,
  };
};

const getPages = async (envId: string): Promise<ApiResult<Array<Page>>> => {
  const response = await protectedFetch(
    envId,
    `https://${import.meta.env.VITE_API_HOST as string}/apps/${envId}/pages`,
  );

  if (response === undefined) {
    return { ok: false, code: "offline" };
  }

  if (!isOk(response)) {
    return { ok: false, code: response.status };
  }

  const rawPages: Envelope<{ pages: Array<RawPage> }> = await response.json();

  if (!isReadable(rawPages)) {
    return { ok: false, code: "outdated" };
  }

  const pages: Array<Page> = rawPages.value.pages.map((page) => ({
    id: page.id,
    title: page.title,
    body: page.body,
    files: page.files.map((file) => ({
      id: file.id,
      name: file.name,
      mediaType: file.media_type,
    })),
  }));

  return {
    ok: true,
    value: pages,
    freshness: rawPages.freshness,
  };
};

const getAnnouncements = async (envId: string): Promise<ApiResult<Array<Announcement>>> => {
  const response = await protectedFetch(
    envId,
    `https://${import.meta.env.VITE_API_HOST as string}/apps/${envId}/announcements`,
  );

  if (response === undefined) {
    return { ok: false, code: "offline" };
  }

  if (!isOk(response)) {
    return { ok: false, code: response.status };
  }

  const rawAnnouncements: Envelope<{ announcements: Array<RawAnnouncement> }> =
    await response.json();

  if (!isReadable(rawAnnouncements)) {
    return { ok: false, code: "outdated" };
  }

  const announcements: Array<Announcement> = rawAnnouncements.value.announcements.map(
    (announcement) => ({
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
    }),
  );

  return {
    ok: true,
    value: announcements,
    freshness: rawAnnouncements.freshness,
  };
};

const getVendors = async (envId: string): Promise<ApiResult<Array<Vendor>>> => {
  const response = await protectedFetch(
    envId,
    `https://${import.meta.env.VITE_API_HOST as string}/apps/${envId}/vendors`,
  );

  if (response === undefined) {
    return { ok: false, code: "offline" };
  }

  if (!isOk(response)) {
    return { ok: false, code: response.status };
  }

  const rawVendors: Envelope<{ vendors: Array<RawVendor> }> = await response.json();

  if (!isReadable(rawVendors)) {
    return { ok: false, code: "outdated" };
  }

  const vendors: Array<Vendor> = rawVendors.value.vendors.map((vendor) => ({
    id: vendor.id,
    name: vendor.name,
    summary: vendor.summary ?? undefined,
    description: vendor.description ?? undefined,
    websiteUrl: vendor.website_url ?? undefined,
    page: vendor.page ?? undefined,
  }));

  return {
    ok: true,
    value: vendors,
    freshness: rawVendors.freshness,
  };
};

const getVendorPages = async (envId: string): Promise<ApiResult<Array<VendorPage>>> => {
  const response = await protectedFetch(
    envId,
    `https://${import.meta.env.VITE_API_HOST as string}/apps/${envId}/vendor-pages`,
  );

  if (response === undefined) {
    return { ok: false, code: "offline" };
  }

  if (!isOk(response)) {
    return { ok: false, code: response.status };
  }

  const rawVendorPages: Envelope<{ vendor_pages: Array<RawVendorPage> }> = await response.json();

  if (!isReadable(rawVendorPages)) {
    return { ok: false, code: "outdated" };
  }

  const vendorPages: Array<VendorPage> = rawVendorPages.value.vendor_pages.map((vendorPage) => ({
    id: vendorPage.id,
    title: vendorPage.title,
    description: vendorPage.description ?? undefined,
  }));

  return {
    ok: true,
    value: vendorPages,
    freshness: rawVendorPages.freshness,
  };
};

const getConfig = async (envId: string): Promise<ApiResult<Config>> => {
  const response = await safeFetch(
    `https://${import.meta.env.VITE_API_HOST as string}/apps/${envId}/config`,
  );

  if (response === undefined) {
    return { ok: false, code: "offline" };
  }

  if (!isOk(response)) {
    return { ok: false, code: response.status };
  }

  const rawConfig: RawConfig = await response.json();

  const config: Config = {
    canonicalEnvId: rawConfig.env_id,
    timezone: rawConfig.timezone ?? undefined,
    dayCutoffTime: rawConfig.day_cutoff_time ?? undefined,
    localCacheMaxAge: rawConfig.local_cache_max_age ?? undefined,
    hideAnnouncements: rawConfig.hide_announcements ?? undefined,
    useFeedback: rawConfig.use_feedback ?? undefined,
    feedbackIcon: rawConfig.feedback_icon ?? undefined,
    feedbackTitle: rawConfig.feedback_title ?? undefined,
    feedbackDetail: rawConfig.feedback_detail ?? undefined,
    feedbackUrl: rawConfig.feedback_url ?? undefined,
    useScheduleSharing: rawConfig.use_schedule_sharing ?? undefined,
    useCalendarExport: rawConfig.use_calendar_export ?? undefined,
    useScheduleSync: rawConfig.use_schedule_sync ?? undefined,
    usePushNotifications: rawConfig.use_push_notifications ?? undefined,
    useMapLink: rawConfig.use_map_link ?? undefined,
    useVendorPages: rawConfig.use_vendor_pages ?? undefined,
  };

  return { ok: true, value: config };
};

const getAlias = async (aliasId: string): Promise<ApiResult<string>> => {
  const response = await safeFetch(
    `https://${import.meta.env.VITE_API_HOST as string}/aliases/${aliasId}`,
  );

  if (response === undefined) {
    return { ok: false, code: "offline" };
  }

  if (!isOk(response)) {
    return { ok: false, code: response.status };
  }

  const rawConfig: RawAlias = await response.json();

  return { ok: true, value: rawConfig.env_id };
};

const postSubscription = async (
  envId: string,
  subscription: PushSubscriptionJSON,
): Promise<ApiResult<void>> => {
  const response = await protectedFetch(
    envId,
    `https://${import.meta.env.VITE_API_HOST as string}/apps/${envId}/subscription`,
    {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(subscription),
    },
  );

  if (response === undefined) {
    return { ok: false, code: "offline" };
  }

  if (!isOk(response)) {
    return { ok: false, code: response.status };
  }

  return { ok: true, value: undefined };
};

const deleteSubscription = async (envId: string, endpoint: string): Promise<ApiResult<void>> => {
  const response = await protectedFetch(
    envId,
    `https://${import.meta.env.VITE_API_HOST as string}/apps/${envId}/subscription`,
    {
      method: "DELETE",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ endpoint }),
    },
  );

  if (response === undefined) {
    return { ok: false, code: "offline" };
  }

  if (!isOk(response)) {
    return { ok: false, code: response.status };
  }

  return { ok: true, value: undefined };
};

const putSchedule = async (
  envId: string,
  syncCode: string,
  schedule: Array<string>,
): Promise<ApiResult<void>> => {
  const response = await protectedFetch(
    envId,
    `https://${import.meta.env.VITE_API_HOST as string}/apps/${envId}/schedule/${syncCode}`,
    {
      method: "PUT",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ schedule }),
    },
  );

  if (response === undefined) {
    return { ok: false, code: "offline" };
  }

  if (!isOk(response)) {
    return { ok: false, code: response.status };
  }

  return { ok: true, value: undefined };
};

const getSchedule = async (envId: string, syncCode: string): Promise<ApiResult<Array<string>>> => {
  const response = await protectedFetch(
    envId,
    `https://${import.meta.env.VITE_API_HOST as string}/apps/${envId}/schedule/${syncCode}`,
  );

  if (response === undefined) {
    return { ok: false, code: "offline" };
  }

  if (!isOk(response)) {
    return { ok: false, code: response.status };
  }

  const body: { schedule: Array<string> } = await response.json();

  return { ok: true, value: body.schedule };
};

const deleteSchedule = async (envId: string, syncCode: string): Promise<ApiResult<void>> => {
  const response = await protectedFetch(
    envId,
    `https://${import.meta.env.VITE_API_HOST as string}/apps/${envId}/schedule/${syncCode}`,
    { method: "DELETE" },
  );

  if (response === undefined) {
    return { ok: false, code: "offline" };
  }

  if (!isOk(response)) {
    return { ok: false, code: response.status };
  }

  return { ok: true, value: undefined };
};

// Check whether a password the user entered is valid, without storing it.
const checkPassword = async (envId: string, password: string): Promise<ApiResult<void>> => {
  const response = await safeFetch(
    `https://${import.meta.env.VITE_API_HOST as string}/apps/${envId}/info`,
    withPassword(undefined, password),
  );

  if (response === undefined) {
    return { ok: false, code: "offline" };
  }

  if (!isOk(response)) {
    return { ok: false, code: response.status };
  }

  return { ok: true, value: undefined };
};

export default {
  checkPassword,
  getEvents,
  getPeople,
  getLocations,
  getInfo,
  getPages,
  getAnnouncements,
  getVendors,
  getVendorPages,
  getConfig,
  getAlias,
  postSubscription,
  deleteSubscription,
  putSchedule,
  getSchedule,
  deleteSchedule,
};
