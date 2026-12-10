import { z } from "zod";

// App 侧同步配置的默认值不放在这里：它们只有 app 使用，已移到
// apps/app/src/features/sync/syncDefaults.ts。本文件只保留三端契约相关的
// 常量（分片大小、发布上限、分页等）与 schema。

export const FILE_CHUNK_SIZE = 128 * 1024;
// A single entry carries its whole directory tree, so the publish body needs a
// cap: the tree is compact (~40 bytes per node) but unbounded by design. This
// bounds POST /entries (and its thumbnails/text), nothing else.
export const MAX_PUBLISH_BYTES = 16 * 1024 * 1024;
// One HTTP query round-trip covers far more ids than the per-message batches
// the WebSocket era needed; the response size (thumbnails included) is the
// real bound, not the request.
export const ENTRY_QUERY_BATCH = 100;
export const ENTRY_PAGE_DEFAULT_LIMIT = 100;
// `/entries/manifest` 每页数量（pageSize 参数）的合法范围；zod schema 与
// 服务器端配置共用这一份。
export const ENTRY_PAGE_SIZE_RANGE = { min: 10, max: 100 } as const;

export const ClipboardKind = {
  Text: "text",
  Files: "files",
  Image: "image",
} as const;
export const ClipboardKindSchema = z.enum([ClipboardKind.Text, ClipboardKind.Files, ClipboardKind.Image]);
export const UploadKindSchema = ClipboardKindSchema.exclude([ClipboardKind.Text]);
export type UploadKind = z.infer<typeof UploadKindSchema>;

// A file is addressed by the sha256 of its content, so identical bytes are one
// entity no matter how many entries, paths or devices reference them.
export const FileIdSchema = z.string().regex(/^[0-9a-f]{64}$/);

// A `files` entry is one nested map: a file leaf is `{f, s}` (content id +
// byte size), a directory is another such map, and an empty directory is `{}`.
// Root names are the top-level keys, so roots/dirs/path arrays all disappear.
export const FileNodeSchema = z.object({
  f: FileIdSchema,
  s: z.number().int().nonnegative(),
});
const NodeNameSchema = z.string().min(1).max(255).regex(/^[^/\\]+$/, "名称不能包含路径分隔符");
export const TreeNodeSchema: z.ZodType<TreeNode> = z.lazy(() =>
  z.union([FileNodeSchema, z.record(NodeNameSchema, TreeNodeSchema)]),
);
export const FileInfoSchema = z.record(NodeNameSchema, TreeNodeSchema);

// An `image` entry references one content-pool blob plus its list thumbnail;
// no fake single-file tree is involved.
export const ImageInfoSchema = z.object({
  fileId: FileIdSchema,
  size: z.number().int().nonnegative(),
  thumbnail: z.string().max(96 * 1024),
});

export const EntryCollectionSchema = z.enum(["history", "favorites", "sticky"]);
export type EntryCollection = z.infer<typeof EntryCollectionSchema>;

export const ClipboardEntrySchema = z.object({
  // Collection is explicit; ids are opaque record identities.
  collection: EntryCollectionSchema.optional(),
  id: z.string(),
  version: z.number().int().positive().safe(),
  // Saved record identities resolved by the server; null means no related copy.
  favoriteId: z.string().nullable().optional(),
  stickyId: z.string().nullable().optional(),
  favoriteFolderId: z.string().uuid().nullable().optional(),
  kind: ClipboardKindSchema,
  content: z.string(),
  html: z.string().optional(),
  rtf: z.string().optional(),
  // Exactly one of these is present, matching `kind`: the nested file map for
  // `files`, the single blob reference for `image`.
  fileInfo: FileInfoSchema.optional(),
  imageInfo: ImageInfoSchema.optional(),
  sourceDeviceId: z.string(),
  createdAt: z.string(),
});

// Every content an entry references, de-duplicated in encounter order. Covers
// both kinds, so server-side availability/GC checks have one entry point.
export function entryContents(entry: { kind: string; fileInfo?: FileInfo; imageInfo?: ImageInfo }): Array<{ fileId: string; size: number }> {
  if (entry.kind === ClipboardKind.Image) {
    return entry.imageInfo ? [{ fileId: entry.imageInfo.fileId, size: entry.imageInfo.size }] : [];
  }
  const contents = new Map<string, number>();
  const walk = (node: TreeNode): void => {
    if (isFileNode(node)) {
      if (!contents.has(node.f)) contents.set(node.f, node.s);
      return;
    }
    for (const child of Object.values(node)) walk(child);
  };
  if (entry.fileInfo) for (const node of Object.values(entry.fileInfo)) walk(node);
  return [...contents].map(([fileId, size]) => ({ fileId, size }));
}

// A leaf holds the content id in `f`; a directory map has no `f` string. A
// directory may legitimately contain a child named "f" — its value is an
// object, not a string, so this check stays unambiguous.
export function isFileNode(node: TreeNode): node is { f: string; s: number } {
  return typeof (node as { f?: unknown }).f === "string";
}

// Full details are fetched only when the local record is missing or outdated.
export const ClipboardManifestEntrySchema = z.object({
  collection: EntryCollectionSchema.optional(),
  id: z.string(),
  version: z.number().int().positive().safe(),
  // Membership is read-only metadata; it does not change a record's revision.
  favoriteId: z.string().nullable().optional(),
  stickyId: z.string().nullable().optional(),
});

export const DeviceSchema = z.object({
  id: z.string(),
  // Opaque client-owned data. The server stores and returns it unchanged.
  deviceInfo: z.string(),
  // Server-owned fields; older clients and local device identity may omit them.
  online: z.boolean().optional(),
  lastOnlineAt: z.string().datetime().nullable().optional(),
});

// `DeviceSchema.id` stays unconstrained on purpose: it validates device
// identity, not length. Request bodies that carry a device id on behalf of the
// sender get this bounded shape instead.
export const DeviceIdSchema = z.string().min(1).max(100);

export const AuthCredentialsSchema = z.object({
  username: z.string().trim().min(3).max(32).regex(/^[a-zA-Z0-9_.-]+$/),
  password: z.string().min(6).max(128),
  // 登录/注册上报设备信息，会话绑定 device.id。
  device: DeviceSchema.extend({ id: DeviceIdSchema }),
});

export const AuthRegisterCredentialsSchema = AuthCredentialsSchema.extend({
  username: AuthCredentialsSchema.shape.username.min(6),
});

export const AuthVerifyCredentialsSchema = AuthCredentialsSchema.omit({ password: true }).extend({
  sessionToken: z.string().min(1).max(256),
});

export const ChangePasswordSchema = z.object({
  currentPassword: z.string().min(6).max(128),
  newPassword: z.string().min(6).max(128),
}).refine((value) => value.currentPassword !== value.newPassword, {
  path: ["newPassword"],
  message: "新密码不能与当前密码相同",
});

// 服务器能力上限，随登录/注册/验证响应和 WebSocket 认证 ACK 下发，变更时广播。
// 客户端自动上传档位不能超过 `maxStoredFileMb`（0 表示服务器禁止保存文件），
// `maxHistoryEntries` 是服务器为账号保留的普通历史条数上限（不含收藏和便签），
// `maxCaptureFileCount` 是单次复制的文件数上限（超过不捕获不同步）。
export type ServerSettings = {
  maxStoredFileMb: number;
  // 剪贴板图片独立于普通文件，0 表示禁止保存图片。
  maxStoredImageMb: number;
  maxHistoryEntries: number;
  maxStickyEntries: number;
  maxCaptureFileCount: number;
};

export const AuthResponseSchema = z.object({
  sessionToken: z.string().min(1),
  expiresAt: z.string(),
  user: z.object({
    username: z.string(),
  }),
  // Settings evolve independently of authentication. Consumers read known
  // fields with local fallbacks; missing or changed settings never reject login.
  settings: z.unknown().optional(),
});

// Entries run over HTTP. The publish response is the sender's confirmation —
// the socket echo the WebSocket flow once waited for no longer exists.
// Identity and revision belong to the server: it assigns the id (arrival order),
// timestamp and version, and deduplicates by content hash. A client may still send its
// local id and clock time; the server drops both.
export const EntryPublishInputSchema = ClipboardEntrySchema.omit({ collection: true, version: true, favoriteId: true, stickyId: true, favoriteFolderId: true }).extend({
  id: z.string().optional(),
  createdAt: z.string().optional(),
});

export const EntryPublishRequestSchema = z.object({
  entry: EntryPublishInputSchema,
});

// Publication only acknowledges the stored identity. History queries validate
// full details and revisions independently; they must not block queue draining.
export const EntryPublishResponseSchema = z.object({ entry: ClipboardEntrySchema.pick({ id: true }) });
export const UploadTokenResponseSchema = z.object({ token: z.string().min(1), expiresAt: z.string().datetime() });
export const ShortcutTextRequestSchema = z.object({
  text: z.string().min(1).refine((text) => text.trim().length > 0, "文本不能为空"),
}).strict();

export const EntryQueryRequestSchema = z.object({
  entryIds: z.array(z.string()).min(1).max(ENTRY_QUERY_BATCH),
}).strict();

// Ids the server does not know are simply absent, not an error.
export const EntryQueryResponseSchema = z.object({ entries: z.array(ClipboardEntrySchema) });

export const EntryDeleteRequestSchema = z.object({
  ids: z.array(z.string().min(1).max(100)).min(1).max(ENTRY_QUERY_BATCH),
}).strict();

// Whether the pool holds the bytes for a batch of content ids — the state the
// per-entry `missing` list used to inline. Size rides along so callers can
// render totals for contents the pool has registered but not received yet.
export const FileStatusSchema = z.object({
  fileId: FileIdSchema,
  size: z.number().int().nonnegative(),
  stored: z.boolean(),
});

export const FileQueryRequestSchema = z.object({
  fileIds: z.array(FileIdSchema).min(1).max(ENTRY_QUERY_BATCH),
});

export const FileQueryResponseSchema = z.object({ files: z.array(FileStatusSchema) });

export const FileAccessRequestSchema = z.object({
  collection: EntryCollectionSchema.default("history"),
  name: z.string().min(1).max(255).regex(/^[^\u0000-\u001f\u007f/\\]+$/),
  preview: z.boolean().optional(),
});
export const FileAccessResponseSchema = z.object({ path: z.string().startsWith("/files/") });

// Offset pagination over entry identities: keyword filter on entry content, an
// inclusive UTC time range, a kind filter, and a 1-based page. The client may
// pick a page size within a bounded range (smaller responses on weak links,
// fewer round-trips on fast ones); absent, the server default applies. Filters
// apply before paging, so a filtered page always holds up to a full page of
// matching rows.
const ManifestQuerySchema = z.object({
  favoriteFolderId: z.union([z.literal("unfiled"), z.string().uuid()]).optional(),
  search: z.string().trim().min(1).max(100).optional(),
  // Either a UTC date (`YYYY-MM-DD`, expanded to the whole day) or a concrete
  // UTC timestamp down to milliseconds, matching how entries are stored.
  dateStart: z.string().regex(/^\d{4}-\d{2}-\d{2}(T\d{2}:\d{2}:\d{2}(\.\d{1,3})?Z)?$/, "dateStart 必须是 UTC 日期或时间戳").optional(),
  dateEnd: z.string().regex(/^\d{4}-\d{2}-\d{2}(T\d{2}:\d{2}:\d{2}(\.\d{1,3})?Z)?$/, "dateEnd 必须是 UTC 日期或时间戳").optional(),
  kind: ClipboardKindSchema.optional(),
  // Source-device filter; absent/empty means no filter. A single value arrives
  // as a plain query string, several as repeated `deviceIds=` params.
  deviceIds: z.preprocess(
    (value) => (value === undefined || Array.isArray(value) ? value : [value]),
    z.array(z.string().min(1).max(128)).max(32).optional(),
  ),
  page: z.coerce.number().int().min(1).max(100000).optional(),
  pageSize: z.coerce.number().int().min(ENTRY_PAGE_SIZE_RANGE.min).max(ENTRY_PAGE_SIZE_RANGE.max).optional(),
});

// Public list endpoints choose the collection; callers only supply filters.
export const HistoryManifestQuerySchema = ManifestQuerySchema.omit({
  favoriteFolderId: true,
}).strict();
export const FavoriteManifestQuerySchema = ManifestQuerySchema.strict();

// Collection selection belongs to the endpoint, never the query filters.
export const EntryManifestQuerySchema = ManifestQuerySchema;

// One page of identities from the requested collection.
// Details arrive through POST /entries/query.
export const EntryManifestResponseSchema = z.object({
  manifest: z.array(ClipboardManifestEntrySchema),
  // Matching rows across all pages (the filters apply before paging), so a
  // client can render "page x of y" and a total without extra requests.
  total: z.number().int().min(0),
});

export const DeviceListResponseSchema = z.object({ devices: z.array(DeviceSchema) });

export const EntryActivateResponseSchema = z.object({ entry: ClipboardEntrySchema });
export const EntryFavoriteRequestSchema = EntryDeleteRequestSchema.extend({
  collection: EntryCollectionSchema.default("history"),
  // true copies the source into favorites; false deletes favorite ids only.
  isFavorite: z.boolean(),
  // Omitted preserves an existing favorite's folder; null explicitly unfiles it.
  favoriteFolderId: z.string().uuid().nullable().optional(),
});

// true copies sources into sticky notes; false deletes sticky ids only.
export const EntryStickyRequestSchema = EntryDeleteRequestSchema.extend({
  collection: EntryCollectionSchema.default("history"),
  isSticky: z.boolean(),
});
// Independent of history pagination and filters; includes every sticky entry.
export const StickyEntriesResponseSchema = z.object({ entries: z.array(ClipboardEntrySchema) });

export const MAX_FAVORITE_FOLDER_DEPTH = 5;
export const FavoriteFolderInputSchema = z.object({
  name: z.string().trim().min(1).max(80),
  parentId: z.string().uuid().nullable(),
});
export const FavoriteFolderSchema = FavoriteFolderInputSchema.extend({
  id: z.string().uuid(),
  entryCount: z.number().int().nonnegative(),
});
export const FavoriteFolderListSchema = z.object({ folders: z.array(FavoriteFolderSchema) });
export type FavoriteFolder = z.infer<typeof FavoriteFolderSchema>;
export type FavoriteFolderInput = z.infer<typeof FavoriteFolderInputSchema>;

// The socket only authenticates the connection and carries server-push
// notifications. Every request/response exchange — listing, querying,
// publishing, activating, deleting entries, plus all file bytes and the file
// download orchestration — runs over HTTP. Device info rides the HTTP login /
// `POST /devices/current`; the server resolves the device from the session.
export const ClientMessageSchema = z.discriminatedUnion("type", [
  z.object({
    type: z.literal("auth"),
    token: z.string().min(1),
  }),
  z.object({ type: z.literal("ping") }),
]);

export const ServerMessageSchema = z.discriminatedUnion("type", [
  z.object({ type: z.literal("favorites.updated") }),
  z.object({ type: z.literal("clipboard.updated"), entries: z.array(ClipboardManifestEntrySchema) }),
  // Reconnection refreshes settings missed while offline.
  z.object({ type: z.literal("auth.ack"), settings: z.unknown().optional() }),
  z.object({ type: z.literal("settings.updated"), settings: z.unknown().optional() }),
  z.object({
    type: z.literal("clipboard.created"),
    // A change notification only invalidates history; details are queried later.
    entry: ClipboardEntrySchema.pick({ id: true }),
  }),
  z.object({
    type: z.literal("clipboard.activated"),
    entry: ClipboardManifestEntrySchema,
  }),
  z.object({
    type: z.literal("clipboard.deleted"),
    entryId: z.string(),
  }),
  z.object({
    type: z.literal("device.presence"),
    device: DeviceSchema.extend({ online: z.boolean() }),
  }),
  // A file may become available after its entry was already synced to another
  // device. Keep that per-file state current without re-sending the entry.
  z.object({
    type: z.literal("file.available"),
    fileId: FileIdSchema,
  }),
  // A device wants bytes the pool does not hold. The session's held GET is
  // the demand itself: the first device that actually holds the content
  // streams it through `PUT /files/relay/:sessionId`.
  z.object({
    type: z.literal("file.requested"),
    sessionId: z.string().min(1),
    fileId: FileIdSchema,
    entryId: z.string(),
    size: z.number().int().nonnegative(),
    offset: z.number().int().nonnegative().optional(),
    endOffset: z.number().int().nonnegative().optional(),
  }),
  z.object({ type: z.literal("pong") }),
  z.object({
    type: z.literal("error"),
    code: z.string(),
    message: z.string(),
  }),
]);

// Every status an upload response can carry, in one place. `stored`: the
// server already holds the whole content, nothing left to send. `ready`:
// `begin` is handing out the chunk ledger, start sending. `accepted`: the
// chunk landed but the file is not complete yet, keep going.
export const UPLOAD_STATUS = {
  stored: "stored",
  ready: "ready",
  accepted: "accepted",
} as const;

// Uploads run over HTTP instead of the WebSocket. There is no session: the
// server tracks an upload as one preallocated file plus a per-chunk ledger, so
// `begin` reports what is already on disk and every PUT answers with the same
// ledger. `missingChunks` is a base64 bitmap over chunk indices where bit 1
// means
// that chunk still has to be sent.
export const UploadBeginRequestSchema = z.object({
  fileId: FileIdSchema,
  name: NodeNameSchema.optional(),
  size: z.number().int().nonnegative(),
  kind: UploadKindSchema.default(ClipboardKind.Files),
});

export const UploadBeginResponseSchema = z.discriminatedUnion("status", [
  z.object({ status: z.literal(UPLOAD_STATUS.stored), fileId: FileIdSchema }),
  z.object({
    status: z.literal(UPLOAD_STATUS.ready),
    missingChunks: z.string(),
    receivedBytes: z.number().int().nonnegative(),
  }),
]);

export const UploadChunkResponseSchema = z.discriminatedUnion("status", [
  z.object({ status: z.literal(UPLOAD_STATUS.stored), fileId: FileIdSchema }),
  z.object({
    status: z.literal(UPLOAD_STATUS.accepted),
    missingChunks: z.string(),
    receivedBytes: z.number().int().nonnegative(),
  }),
]);

export type ClipboardKind = z.infer<typeof ClipboardKindSchema>;
// Recursive tree types are written by hand: `z.infer` over `z.lazy` recursion
// struggles to name the recursive reference on its own.
export type TreeNode = { f: string; s: number } | { [name: string]: TreeNode };
export type FileInfo = { [rootName: string]: TreeNode };
export type ImageInfo = z.infer<typeof ImageInfoSchema>;
export type ClipboardEntry = z.infer<typeof ClipboardEntrySchema>;
export type ClipboardManifestEntry = z.infer<typeof ClipboardManifestEntrySchema>;
export type Device = z.infer<typeof DeviceSchema>;
export type AuthCredentials = z.infer<typeof AuthCredentialsSchema>;
export type AuthResponse = z.infer<typeof AuthResponseSchema>;
export type EntryPublishInput = z.infer<typeof EntryPublishInputSchema>;
export type EntryPublishRequest = z.infer<typeof EntryPublishRequestSchema>;
export type EntryPublishResponse = z.infer<typeof EntryPublishResponseSchema>;
export type EntryQueryRequest = z.infer<typeof EntryQueryRequestSchema>;
export type EntryQueryResponse = z.infer<typeof EntryQueryResponseSchema>;
export type FileStatus = z.infer<typeof FileStatusSchema>;
export type FileQueryRequest = z.infer<typeof FileQueryRequestSchema>;
export type FileQueryResponse = z.infer<typeof FileQueryResponseSchema>;
export type EntryActivateResponse = z.infer<typeof EntryActivateResponseSchema>;
export type EntryManifestQuery = z.infer<typeof EntryManifestQuerySchema>;
export type EntryManifestResponse = z.infer<typeof EntryManifestResponseSchema>;
export type DeviceListResponse = z.infer<typeof DeviceListResponseSchema>;
export type UploadBeginRequest = z.infer<typeof UploadBeginRequestSchema>;
export type UploadBeginResponse = z.infer<typeof UploadBeginResponseSchema>;
export type UploadChunkResponse = z.infer<typeof UploadChunkResponseSchema>;
// The demand message itself: the requester's held GET created a relay session
// and the holder streams bytes into it via `PUT /files/relay/:sessionId`.
export type FileRelayRequest = Extract<ServerMessage, { type: "file.requested" }>;
export type ClientMessage = z.infer<typeof ClientMessageSchema>;
export type ServerMessage = z.infer<typeof ServerMessageSchema>;
