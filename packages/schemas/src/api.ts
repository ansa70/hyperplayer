import { z } from "zod";
import {
  Album,
  AlbumList,
  AlbumPage,
  Artist,
  ArtistPage,
  Id,
  LibraryStatus,
  Lyrics,
  SetLibraryFolders,
  NowPlaying,
  Waveform,
  SearchResults,
  TrackCredits,
  StreamFormat,
  TrackPage,
  Track,
  TrackList,
  TrackMarks,
  TrackProperties,
  TrackTrim,
  UpdateTrackProperties,
  UploadInfo,
} from "./models.ts";
import {
  AddToPlaylist,
  AddToQueue,
  Advance,
  CreatePlaylist,
  Jump,
  MoveEntry,
  Ok,
  Playlist,
  PlaylistList,
  QueueState,
  SetQueue,
  UpdatePlaylist,
  UpdateQueue,
} from "./library.ts";
import {
  ConnectLastfm,
  ConnectListenBrainz,
  HistoryStats,
  LastfmAuthorization,
  ListenPage,
  PlayingNow,
  RecordListen,
  ScrobbleSettings,
} from "./history.ts";
import {
  AuthStatus,
  ChangePassword,
  CreateUser,
  DeviceId,
  DeviceList,
  Login,
  Me,
  Onboard,
  Preferences,
  Session,
  UpdateMe,
  UpdatePreferences,
  UpdateUser,
  User,
  UserList,
  CreateInvite,
  CreatedInvite,
  InviteCode,
  InviteList,
  InviteStatus,
  SignUp,
} from "./auth.ts";
import { AddSource, SyncPage, SyncQuery } from "./sources.ts";
import {
  AddRadioStation,
  RadioCodec,
  RadioFacets,
  RadioNowPlaying,
  RadioOrder,
  RadioStation,
  RadioStationId,
  RadioStationList,
  RadioStationPage,
} from "./radio.ts";

type Method = "GET" | "POST" | "PUT" | "PATCH" | "DELETE";

/**
 * Who may call an endpoint:
 * - `public`: anyone;
 * - `session`: any signed-in device, even one that must still replace a default password;
 * - `user`: signed-in devices with a real password (the default, so forgetting to
 *   declare it can never open an endpoint up);
 * - `admin`: admins only.
 */
export type Access = "public" | "session" | "user" | "admin";

/** A JSON endpoint: request and response bodies are described by Zod schemas. */
export interface JsonEndpoint<
  P extends z.ZodType = z.ZodType,
  Q extends z.ZodType = z.ZodType,
  R extends z.ZodType = z.ZodType,
  B extends z.ZodType = z.ZodType,
> {
  kind: "json";
  method: Method;
  path: string;
  summary: string;
  access: Access;
  params: P;
  query: Q;
  /** Request body; `NoBody` for endpoints without one. Bodies must be registered models. */
  body: B;
  response: R;
}

/** A binary endpoint (audio, images): the response is a raw byte stream. */
export interface BinaryEndpoint<P extends z.ZodType = z.ZodType, Q extends z.ZodType = z.ZodType> {
  kind: "binary";
  method: Method;
  path: string;
  summary: string;
  access: Access;
  params: P;
  query: Q;
  contentTypes: string[];
}

/**
 * An upload: the request body is a raw file (one of `contentTypes`), the response JSON.
 * The file's name is a path parameter, for its type.
 */
export interface UploadEndpoint<P extends z.ZodType = z.ZodType, R extends z.ZodType = z.ZodType> {
  kind: "upload";
  method: Method;
  path: string;
  summary: string;
  access: Access;
  params: P;
  query: z.ZodType;
  contentTypes: string[];
  response: R;
}

export type Endpoint = JsonEndpoint | BinaryEndpoint | UploadEndpoint;

const NoParams = z.object({});
const NoQuery = z.object({});
export const NoBody = z.undefined();
const IdParams = z.object({ id: Id });
const EntryParams = z.object({ id: Id, entryId: Id });
const QueueEntryParams = z.object({ entryId: Id });
const DeviceParams = z.object({ id: DeviceId });
const StationParams = z.object({ id: RadioStationId });

export const Pagination = z.object({
  offset: z.coerce.number().int().nonnegative().default(0),
  limit: z.coerce.number().int().min(1).max(500).default(100),
});

const json = <
  P extends z.ZodType,
  Q extends z.ZodType,
  R extends z.ZodType,
  B extends z.ZodType = typeof NoBody,
>(
  e: Omit<JsonEndpoint<P, Q, R, B>, "kind" | "body" | "access"> & { body?: B; access?: Access },
): JsonEndpoint<P, Q, R, B> => ({ kind: "json", access: "user", ...e, body: (e.body ?? NoBody) as B });

const upload = <P extends z.ZodType, R extends z.ZodType>(
  e: Omit<UploadEndpoint<P, R>, "kind" | "access" | "query"> & { access?: Access },
): UploadEndpoint<P, R> => ({ kind: "upload", access: "user", query: NoQuery, ...e });

const binary = <P extends z.ZodType, Q extends z.ZodType>(
  e: Omit<BinaryEndpoint<P, Q>, "kind" | "access"> & { access?: Access },
): BinaryEndpoint<P, Q> => ({ kind: "binary", access: "user", ...e });

/**
 * The HTTP API contract. Paths use `{param}` placeholders (OpenAPI style);
 * the server converts them to its router's syntax.
 */
export const api = {
  // -------------------------------------------------------------------- auth
  authStatus: json({
    method: "GET",
    path: "/api/auth/status",
    summary: "Server version, and whether the default admin account is still unclaimed",
    access: "public",
    params: NoParams,
    query: NoQuery,
    response: AuthStatus,
  }),
  login: json({
    method: "POST",
    path: "/api/auth/login",
    summary: "Sign in a device; returns its bearer token",
    access: "public",
    params: NoParams,
    query: NoQuery,
    body: Login,
    response: Session,
  }),
  logout: json({
    method: "POST",
    path: "/api/auth/logout",
    summary: "Sign out this device (revokes its token)",
    access: "session",
    params: NoParams,
    query: NoQuery,
    response: Ok,
  }),
  me: json({
    method: "GET",
    path: "/api/me",
    summary: "The signed-in user and device",
    access: "session",
    params: NoParams,
    query: NoQuery,
    response: Me,
  }),
  changePassword: json({
    method: "POST",
    path: "/api/me/password",
    summary: "Change your password (signs out your other devices)",
    access: "session",
    params: NoParams,
    query: NoQuery,
    body: ChangePassword,
    response: Ok,
  }),
  listDevices: json({
    method: "GET",
    path: "/api/me/devices",
    summary: "Your signed-in devices",
    params: NoParams,
    query: NoQuery,
    response: DeviceList,
  }),
  revokeDevice: json({
    method: "DELETE",
    path: "/api/me/devices/{id}",
    summary: "Sign out one of your devices",
    params: DeviceParams,
    query: NoQuery,
    response: Ok,
  }),
  onboard: json({
    method: "POST",
    path: "/api/auth/onboard",
    summary:
      "First run: create the everyday user and hand it this device (with its queue) and the playlists made so far",
    access: "admin",
    params: NoParams,
    query: NoQuery,
    body: Onboard,
    response: Session,
  }),
  inviteStatus: json({
    method: "GET",
    path: "/api/auth/invites/{code}",
    summary: "Whether an invite can still be used (404 when unknown, used or expired)",
    access: "public",
    params: z.object({ code: InviteCode }),
    query: NoQuery,
    response: InviteStatus,
  }),
  signUp: json({
    method: "POST",
    path: "/api/auth/signup",
    summary:
      "Create an account from an invite and sign this device in; it sees only its own uploads until an admin grants the shared library",
    access: "public",
    params: NoParams,
    query: NoQuery,
    body: SignUp,
    response: Session,
  }),
  getPreferences: json({
    method: "GET",
    path: "/api/me/preferences",
    summary: "Your preferences",
    params: NoParams,
    query: NoQuery,
    response: Preferences,
  }),
  updatePreferences: json({
    method: "PATCH",
    path: "/api/me/preferences",
    summary: "Change some of your preferences",
    params: NoParams,
    query: NoQuery,
    body: UpdatePreferences,
    response: Preferences,
  }),
  listUsers: json({
    method: "GET",
    path: "/api/users",
    summary: "All accounts",
    access: "admin",
    params: NoParams,
    query: NoQuery,
    response: UserList,
  }),
  createUser: json({
    method: "POST",
    path: "/api/users",
    summary: "Create an account",
    access: "admin",
    params: NoParams,
    query: NoQuery,
    body: CreateUser,
    response: User,
  }),

  listInvites: json({
    method: "GET",
    path: "/api/invites",
    summary: "Invites: unused ones first, then those used or expired",
    access: "admin",
    params: NoParams,
    query: NoQuery,
    response: InviteList,
  }),
  createInvite: json({
    method: "POST",
    path: "/api/invites",
    summary: "Make a single-use invite link; its code is returned only this once",
    access: "admin",
    params: NoParams,
    query: NoQuery,
    body: CreateInvite,
    response: CreatedInvite,
  }),
  deleteInvite: json({
    method: "DELETE",
    path: "/api/invites/{id}",
    summary: "Withdraw an invite (an account made with it stays)",
    access: "admin",
    params: IdParams,
    query: NoQuery,
    response: Ok,
  }),

  updateMe: json({
    method: "PATCH",
    path: "/api/me",
    summary: "Update the caller's profile",
    params: NoParams,
    query: NoQuery,
    body: UpdateMe,
    response: User,
  }),
  updateUser: json({
    method: "PATCH",
    path: "/api/users/{id}",
    summary: "Change a user's name, admin rights or shared-library access, or give them a temporary password",
    access: "admin",
    params: IdParams,
    query: NoQuery,
    body: UpdateUser,
    response: User,
  }),
  deleteUser: json({
    method: "DELETE",
    path: "/api/users/{id}",
    summary: "Delete a user with their devices, playlists, queues, history and scrobbling",
    access: "admin",
    params: IdParams,
    query: NoQuery,
    response: Ok,
  }),
  libraryStatus: json({
    method: "GET",
    path: "/api/library/status",
    summary: "Library statistics and scan state",
    params: NoParams,
    query: NoQuery,
    response: LibraryStatus,
  }),
  libraryScan: json({
    method: "POST",
    path: "/api/library/scan",
    summary: "Start a library rescan (returns immediately)",
    access: "admin",
    params: NoParams,
    query: NoQuery,
    response: LibraryStatus,
  }),
  cancelLibraryScan: json({
    method: "POST",
    path: "/api/library/scan/cancel",
    summary: "Stop the running scan: tracks read so far stay, none are removed",
    access: "admin",
    params: NoParams,
    query: NoQuery,
    response: LibraryStatus,
  }),
  setLibraryFolders: json({
    method: "PUT",
    path: "/api/library/folders",
    summary: "Replace the music folders (each must exist on the server) and rescan",
    access: "admin",
    params: NoParams,
    query: NoQuery,
    body: SetLibraryFolders,
    response: LibraryStatus,
  }),
  listArtists: json({
    method: "GET",
    path: "/api/artists",
    summary: "List artists alphabetically",
    params: NoParams,
    query: Pagination,
    response: ArtistPage,
  }),
  getArtist: json({
    method: "GET",
    path: "/api/artists/{id}",
    summary: "Full artist profile",
    params: IdParams,
    query: NoQuery,
    response: Artist,
  }),
  getArtistAlbums: json({
    method: "GET",
    path: "/api/artists/{id}/albums",
    summary: "Albums by an artist, newest first",
    params: IdParams,
    query: NoQuery,
    response: AlbumList,
  }),
  listAlbums: json({
    method: "GET",
    path: "/api/albums",
    summary: "List albums",
    params: NoParams,
    query: Pagination.extend({
      sort: z.enum(["title", "artist", "year", "added"]).default("artist"),
    }),
    response: AlbumPage,
  }),
  getAlbum: json({
    method: "GET",
    path: "/api/albums/{id}",
    summary: "Album with its tracks",
    params: IdParams,
    query: NoQuery,
    response: Album,
  }),
  listTracks: json({
    method: "GET",
    path: "/api/tracks",
    summary: "List tracks",
    params: NoParams,
    query: Pagination,
    response: TrackPage,
  }),
  nowPlaying: json({
    method: "GET",
    path: "/api/tracks/{id}/now-playing",
    summary: "Track, album, artist and related albums for the now-playing screen",
    params: IdParams,
    query: NoQuery,
    response: NowPlaying,
  }),
  trackCredits: json({
    method: "GET",
    path: "/api/tracks/{id}/credits",
    summary: "Musicians and other contributors on a track",
    params: IdParams,
    query: NoQuery,
    response: TrackCredits,
  }),
  waveform: json({
    method: "GET",
    path: "/api/tracks/{id}/waveform",
    summary: "A track's waveform for seek bars (computed on first request, then cached)",
    params: IdParams,
    query: NoQuery,
    response: Waveform,
  }),
  setTrackTrim: json({
    method: "PUT",
    path: "/api/tracks/{id}/trim",
    summary:
      "Set the part of a track to play (both null: all of it, and don't offer to trim it again); for every user",
    params: IdParams,
    query: NoQuery,
    body: TrackTrim,
    response: Track,
  }),
  setTrackMarks: json({
    method: "PUT",
    path: "/api/tracks/{id}/marks",
    summary:
      "Mark a track as one of the caller's favourites, or leave it out of their whole-library shuffle (or undo either)",
    params: IdParams,
    query: NoQuery,
    body: TrackMarks,
    response: Track,
  }),
  trackProperties: json({
    method: "GET",
    path: "/api/tracks/{id}/properties",
    summary:
      "Everything about a track: its file, its tags (the file's and as edited), and the caller's listens",
    params: IdParams,
    query: NoQuery,
    response: TrackProperties,
  }),
  updateTrackProperties: json({
    method: "PUT",
    path: "/api/tracks/{id}/properties",
    summary:
      "Edit a track's tags (in HyperPlayer only, the file is never changed), its volume and the part played; for every user",
    params: IdParams,
    query: NoQuery,
    body: UpdateTrackProperties,
    response: TrackProperties,
  }),
  listFavourites: json({
    method: "GET",
    path: "/api/favourites",
    summary: "The caller's favourite tracks, the latest first",
    params: NoParams,
    query: NoQuery,
    response: TrackList,
  }),
  listShuffleExclusions: json({
    method: "GET",
    path: "/api/shuffle-exclusions",
    summary:
      "The tracks the caller's shuffle button leaves out when drawing from the whole library, the latest first",
    params: NoParams,
    query: NoQuery,
    response: TrackList,
  }),
  lyrics: json({
    method: "GET",
    path: "/api/tracks/{id}/lyrics",
    summary: "Lyrics for a track: from a .lrc file beside it, its tags, or LRCLIB (synced when available)",
    params: IdParams,
    query: NoQuery,
    response: Lyrics,
  }),
  enrichArtist: json({
    method: "POST",
    path: "/api/artists/{id}/enrich",
    summary: "Re-fetch external metadata for an artist (returns immediately)",
    access: "admin",
    params: IdParams,
    query: NoQuery,
    response: LibraryStatus,
  }),
  search: json({
    method: "GET",
    path: "/api/search",
    summary: "Search artists, albums and tracks",
    params: NoParams,
    query: z.object({
      q: z.string().min(1),
      limit: z.coerce.number().int().min(1).max(100).default(20),
    }),
    response: SearchResults,
  }),
  // --------------------------------------------------------------- playlists
  listPlaylists: json({
    method: "GET",
    path: "/api/playlists",
    summary: "All playlists, most recently updated first",
    params: NoParams,
    query: NoQuery,
    response: PlaylistList,
  }),
  createPlaylist: json({
    method: "POST",
    path: "/api/playlists",
    summary: "Create a playlist, optionally with initial tracks",
    params: NoParams,
    query: NoQuery,
    body: CreatePlaylist,
    response: Playlist,
  }),
  getPlaylist: json({
    method: "GET",
    path: "/api/playlists/{id}",
    summary: "A playlist with its entries",
    params: IdParams,
    query: NoQuery,
    response: Playlist,
  }),
  updatePlaylist: json({
    method: "PATCH",
    path: "/api/playlists/{id}",
    summary: "Rename or re-describe a playlist",
    params: IdParams,
    query: NoQuery,
    body: UpdatePlaylist,
    response: Playlist,
  }),
  deletePlaylist: json({
    method: "DELETE",
    path: "/api/playlists/{id}",
    summary: "Delete a playlist",
    params: IdParams,
    query: NoQuery,
    response: Ok,
  }),
  addToPlaylist: json({
    method: "POST",
    path: "/api/playlists/{id}/entries",
    summary: "Add tracks, an album, an artist or another playlist",
    params: IdParams,
    query: NoQuery,
    body: AddToPlaylist,
    response: Playlist,
  }),
  removeFromPlaylist: json({
    method: "DELETE",
    path: "/api/playlists/{id}/entries/{entryId}",
    summary: "Remove one entry",
    params: EntryParams,
    query: NoQuery,
    response: Playlist,
  }),
  movePlaylistEntry: json({
    method: "POST",
    path: "/api/playlists/{id}/entries/{entryId}/move",
    summary: "Move an entry to another position",
    params: EntryParams,
    query: NoQuery,
    body: MoveEntry,
    response: Playlist,
  }),

  // ----------------------------------------------------------------- history
  recordListen: json({
    method: "POST",
    path: "/api/history",
    summary: "Record a listen (only plays meeting the listen rule count; repeats of one listen are ignored)",
    params: NoParams,
    query: NoQuery,
    body: RecordListen,
    response: Ok,
  }),
  listHistory: json({
    method: "GET",
    path: "/api/history",
    summary: "The caller's listens, most recent first",
    params: NoParams,
    query: Pagination,
    response: ListenPage,
  }),
  historyStats: json({
    method: "GET",
    path: "/api/history/stats",
    summary: "The caller's most played tracks and artists over recent days",
    params: NoParams,
    query: z.object({
      days: z.coerce.number().int().min(1).max(36500).default(30),
      limit: z.coerce.number().int().min(1).max(100).default(10),
    }),
    response: HistoryStats,
  }),

  playingNow: json({
    method: "POST",
    path: "/api/me/now-playing",
    summary: 'Report the track that just started playing, for the scrobbling services\' "now playing"',
    params: NoParams,
    query: NoQuery,
    body: PlayingNow,
    response: Ok,
  }),
  getScrobbling: json({
    method: "GET",
    path: "/api/me/scrobbling",
    summary: "The caller's scrobbling accounts and their state",
    params: NoParams,
    query: NoQuery,
    response: ScrobbleSettings,
  }),
  connectListenBrainz: json({
    method: "PUT",
    path: "/api/me/scrobbling/listenbrainz",
    summary:
      "Send the caller's future listens to ListenBrainz (the token is checked with ListenBrainz first)",
    params: NoParams,
    query: NoQuery,
    body: ConnectListenBrainz,
    response: ScrobbleSettings,
  }),
  disconnectListenBrainz: json({
    method: "DELETE",
    path: "/api/me/scrobbling/listenbrainz",
    summary: "Stop sending listens to ListenBrainz and forget the token (unsent listens are dropped)",
    params: NoParams,
    query: NoQuery,
    response: ScrobbleSettings,
  }),
  authorizeLastfm: json({
    method: "POST",
    path: "/api/me/scrobbling/lastfm/authorize",
    summary:
      "Start connecting Last.fm: returns a page where the user allows HyperPlayer, and the token to connect with afterwards",
    params: NoParams,
    query: NoQuery,
    response: LastfmAuthorization,
  }),
  connectLastfm: json({
    method: "PUT",
    path: "/api/me/scrobbling/lastfm",
    summary:
      "Send the caller's future listens to Last.fm, once they've allowed the token (409 not_authorized until then)",
    params: NoParams,
    query: NoQuery,
    body: ConnectLastfm,
    response: ScrobbleSettings,
  }),
  disconnectLastfm: json({
    method: "DELETE",
    path: "/api/me/scrobbling/lastfm",
    summary: "Stop sending listens to Last.fm and forget the session (unsent listens are dropped)",
    params: NoParams,
    query: NoQuery,
    response: ScrobbleSettings,
  }),

  // ------------------------------------------------------------------- queue
  getQueue: json({
    method: "GET",
    path: "/api/queue",
    summary: "This device's play queue (empty if it has none yet)",
    params: NoParams,
    query: NoQuery,
    response: QueueState,
  }),
  setQueue: json({
    method: "PUT",
    path: "/api/queue",
    summary: "Replace the queue and start playing from a position",
    params: NoParams,
    query: NoQuery,
    body: SetQueue,
    response: QueueState,
  }),
  updateQueue: json({
    method: "PATCH",
    path: "/api/queue",
    summary: "Change shuffle/repeat or save the playback position",
    params: NoParams,
    query: NoQuery,
    body: UpdateQueue,
    response: QueueState,
  }),
  clearQueue: json({
    method: "DELETE",
    path: "/api/queue",
    summary: "Empty the queue",
    params: NoParams,
    query: NoQuery,
    response: QueueState,
  }),
  addToQueue: json({
    method: "POST",
    path: "/api/queue/entries",
    summary: "Queue tracks next or at the end",
    params: NoParams,
    query: NoQuery,
    body: AddToQueue,
    response: QueueState,
  }),
  removeFromQueue: json({
    method: "DELETE",
    path: "/api/queue/entries/{entryId}",
    summary: "Remove an entry from the queue",
    params: QueueEntryParams,
    query: NoQuery,
    response: QueueState,
  }),
  advanceQueue: json({
    method: "POST",
    path: "/api/queue/next",
    summary: "Move to the next track (honouring repeat)",
    params: NoParams,
    query: NoQuery,
    body: Advance,
    response: QueueState,
  }),
  rewindQueue: json({
    method: "POST",
    path: "/api/queue/previous",
    summary: "Move to the previous track",
    params: NoParams,
    query: NoQuery,
    response: QueueState,
  }),
  jumpInQueue: json({
    method: "POST",
    path: "/api/queue/jump",
    summary: "Make an entry the current track",
    params: NoParams,
    query: NoQuery,
    body: Jump,
    response: QueueState,
  }),

  sync: json({
    method: "GET",
    path: "/api/sync",
    summary: "The catalog for another library to copy: everything, or what changed since a revision",
    params: NoParams,
    query: SyncQuery,
    response: SyncPage,
  }),
  addSource: json({
    method: "POST",
    path: "/api/library/sources",
    summary: "Add a server's music to this library (a standalone player's) and sync it",
    access: "admin",
    params: NoParams,
    query: NoQuery,
    body: AddSource,
    response: LibraryStatus,
  }),
  removeSource: json({
    method: "DELETE",
    path: "/api/library/sources/{id}",
    summary: "Take a server's music out of this library",
    access: "admin",
    params: IdParams,
    query: NoQuery,
    response: LibraryStatus,
  }),
  importSourcePlaylists: json({
    method: "POST",
    path: "/api/library/sources/{id}/playlists",
    summary:
      "Copy the playlists of the server's account into this library; ones copied before are brought up to date",
    access: "admin",
    params: IdParams,
    query: NoQuery,
    response: LibraryStatus,
  }),
  // ----------------------------------------------------------------- uploads
  uploadInfo: json({
    method: "GET",
    path: "/api/uploads",
    summary: "Whether uploads are on, their limits, and how much the caller has uploaded",
    params: NoParams,
    query: NoQuery,
    response: UploadInfo,
  }),
  listUploads: json({
    method: "GET",
    path: "/api/uploads/tracks",
    summary: "The caller's uploads, newest first",
    params: NoParams,
    query: Pagination,
    response: TrackPage,
  }),
  uploadTrack: upload({
    method: "PUT",
    path: "/api/uploads/{name}",
    summary:
      "Upload an audio file (the body; `name` is its file name): filed by its tags, added to the caller's library only",
    params: z.object({ name: z.string().min(1).max(255) }),
    contentTypes: ["audio/*", "application/octet-stream"],
    response: Track,
  }),
  deleteUpload: json({
    method: "DELETE",
    path: "/api/uploads/{id}",
    summary: "Delete an upload (its owner, or an admin): the file and the track",
    params: IdParams,
    query: NoQuery,
    response: Ok,
  }),
  // ------------------------------------------------------------------- radio
  searchRadio: json({
    method: "GET",
    path: "/api/radio/stations",
    summary:
      "Search the Radio Browser directory (any of the filters, or none for the top stations); working stations only",
    params: NoParams,
    query: z.object({
      /** Part of the station's name. */
      q: z.string().trim().max(200).optional(),
      /** ISO 3166-1 alpha-2 code. */
      country: z
        .string()
        .regex(/^[A-Za-z]{2}$/)
        .transform((c) => c.toUpperCase())
        .optional(),
      language: z.string().trim().min(1).max(100).optional(),
      tag: z.string().trim().min(1).max(100).optional(),
      order: RadioOrder.default("popular"),
      offset: z.coerce.number().int().nonnegative().max(10_000).default(0),
      limit: z.coerce.number().int().min(1).max(200).default(50),
    }),
    response: RadioStationPage,
  }),
  getRadioStation: json({
    method: "GET",
    path: "/api/radio/stations/{id}",
    summary: "A station: from the directory, or one the caller added",
    params: StationParams,
    query: NoQuery,
    response: RadioStation,
  }),
  addRadioStation: json({
    method: "POST",
    path: "/api/radio/stations",
    summary: "Add a station by its stream address; it's the caller's only, and among their favourites",
    params: NoParams,
    query: NoQuery,
    body: AddRadioStation,
    response: RadioStation,
  }),
  radioCountries: json({
    method: "GET",
    path: "/api/radio/countries",
    summary: "Countries with stations in the directory",
    params: NoParams,
    query: NoQuery,
    response: RadioFacets,
  }),
  radioLanguages: json({
    method: "GET",
    path: "/api/radio/languages",
    summary: "Languages of the directory's stations",
    params: NoParams,
    query: NoQuery,
    response: RadioFacets,
  }),
  radioTags: json({
    method: "GET",
    path: "/api/radio/tags",
    summary: "The directory's most used tags (genres, mostly)",
    params: NoParams,
    query: z.object({ limit: z.coerce.number().int().min(1).max(1000).default(200) }),
    response: RadioFacets,
  }),
  listRadioFavourites: json({
    method: "GET",
    path: "/api/radio/favourites",
    summary: "The caller's favourite stations, the ones they added included, in the order they were added",
    params: NoParams,
    query: NoQuery,
    response: RadioStationList,
  }),
  addRadioFavourite: json({
    method: "PUT",
    path: "/api/radio/favourites/{id}",
    summary: "Add a directory station to the caller's favourites",
    params: StationParams,
    query: NoQuery,
    response: RadioStation,
  }),
  removeRadioFavourite: json({
    method: "DELETE",
    path: "/api/radio/favourites/{id}",
    summary: "Take a station out of the caller's favourites (one they added is deleted)",
    params: StationParams,
    query: NoQuery,
    response: Ok,
  }),
  radioStream: binary({
    method: "GET",
    path: "/api/radio/stations/{id}/stream",
    summary:
      "A station's live audio: as the station sends it when that's one of the `direct` types, else transcoded to `format`",
    params: StationParams,
    query: z.object({
      /** Comma-separated stream types the player plays as they come; empty: always transcode. */
      direct: z
        .string()
        .default("mp3,aac")
        .transform((v) => v.split(",").filter(Boolean))
        .pipe(z.array(RadioCodec)),
      format: z.enum(["mp3", "aac", "opus", "vorbis"]).default("mp3"),
      /** In kbit/s, for a transcode. */
      bitrate: z.coerce.number().int().min(32).max(320).default(192),
    }),
    contentTypes: ["audio/*"],
  }),
  radioNowPlaying: json({
    method: "GET",
    path: "/api/radio/stations/{id}/now-playing",
    summary: "The song a station is playing (known while it's being listened to through this server)",
    params: StationParams,
    query: NoQuery,
    response: RadioNowPlaying,
  }),
  radioLogo: binary({
    method: "GET",
    path: "/api/radio/stations/{id}/logo",
    summary: "A station's logo, fetched from the station's site and cached, as WebP",
    params: StationParams,
    query: z.object({ size: z.coerce.number().int().min(16).max(512).default(128) }),
    contentTypes: ["image/webp"],
  }),
  stream: binary({
    method: "GET",
    path: "/api/stream/{id}",
    summary: "Audio stream of a track, original or transcoded",
    params: IdParams,
    query: z.object({
      format: StreamFormat.default("original"),
      /** Target bitrate in kbit/s for lossy transcodes. */
      bitrate: z.coerce.number().int().min(32).max(512).optional(),
      /**
       * Start offset in seconds for transcoded streams, used to resume after a quality
       * switch or to seek. Originals seek with HTTP Range requests instead.
       */
      start: z.coerce.number().min(0).optional(),
    }),
    contentTypes: ["audio/*"],
  }),
  artwork: binary({
    method: "GET",
    path: "/api/artwork/{id}",
    summary: "Artwork image, optionally resized",
    params: IdParams,
    query: z.object({
      size: z.coerce.number().int().min(16).max(4096).optional(),
    }),
    contentTypes: ["image/*"],
  }),
} as const satisfies Record<string, Endpoint>;

export type Api = typeof api;
