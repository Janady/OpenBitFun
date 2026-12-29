import { Buffer } from "buffer";
import { cleanup, computed, platform, signal, type Signal } from "nsh";
import { getEntryConfig, localSkinMediaUrl, readThemeMedia, releaseLocalSkinMediaUrl } from "../api";
import { backendConnection, entryDeviceId } from "../bridge";
import { tr } from "../i18n";
import { useLocalSkinMedia, waitForAppearanceWrite } from "../themeStore";
import { pushToast } from "./overlays";

interface SharedWallpaper {
  url: Signal<string | undefined>;
  users: number;
  lease?: string;
}

// The same URL can appear in several panes. An approval (or dismissal) is
// local to that exact URL, connection and entry, never synced with the skin.
export const mediaScope = computed(() => ({
  connection: backendConnection(),
  entry: entryDeviceId(),
  decisions: signal<ReadonlyMap<string, boolean>>(new Map()),
  transfers: new Map<string, SharedTransfer>(),
  wallpapers: new Map<string, SharedWallpaper>(),
}));

/** Desktop media is served to native decoders. Legacy hosts return
 * images as data URLs. Only mounted panes own a lease or pending transfer. */
export function useWallpaper(src: string) {
  const scope = mediaScope();
  let record = scope.wallpapers.get(src);
  if (!record) {
    const item: SharedWallpaper = { users: 0, url: signal<string>() };
    record = item;
    scope.wallpapers.set(src, item);
    const visible = () => item.users > 0 && mediaScope() === scope;
    void waitForAppearanceWrite()
      .then(async () => {
        if (!visible()) return;
        if (useLocalSkinMedia()) {
          const url = await localSkinMediaUrl(src);
          if (!visible()) return releaseLocalSkinMediaUrl(url);
          item.lease = url;
          item.url.set(url);
          return;
        }
        if (!src.startsWith("skin-image:")) throw new Error("Local wallpaper player is unavailable");
        const value = await getEntryConfig("appearance.skin_image." + src.slice("skin-image:".length));
        if (!visible()) return;
        if (typeof value !== "string" || !/^data:image\/(png|jpeg|webp);base64,/.test(value)) {
          throw new Error("Invalid wallpaper response");
        }
        item.url.set(value);
      }).catch(() => {
        if (visible()) pushToast(tr("settings.appearance.skinMediaUnavailable"), "warning");
      });
  }
  const shared = record;
  shared.users++;
  cleanup(() => {
    if (--shared.users === 0) {
      scope.wallpapers.delete(src);
      if (shared.lease) releaseLocalSkinMediaUrl(shared.lease);
    }
  });
  return shared.url;
}

type MediaPart = Awaited<ReturnType<typeof readThemeMedia>>;
interface SharedTransfer {
  readers: Set<{ offset: number }>;
  parts: Map<number, Promise<MediaPart>>;
  url?: Promise<string | undefined>;
}

// The native NSH Image decoder declines encoded files larger than 64 MiB.
// Stream those through the OS web engine instead of assembling a data URL.
const NATIVE_IMAGE_BYTES = 64 * 1024 * 1024;

/** Share one browser object URL or native image among all panes. Each
 * isolated native stream pulls its next chunk after consuming the last.
 * Retain only the parts that another mounted pane has yet to consume. */
export function useSkinTransfer(src: string) {
  const scope = mediaScope();
  const image = src.startsWith("skin-image:");
  const transfer: SharedTransfer = scope.transfers.get(src) ?? { readers: new Set(), parts: new Map() };
  scope.transfers.set(src, transfer);
  const reader = { offset: 0 };
  transfer.readers.add(reader);

  function discardConsumed() {
    const consumed = Math.min(...Array.from(transfer.readers, item => item.offset));
    for (const offset of transfer.parts.keys()) if (offset < consumed) transfer.parts.delete(offset);
  }
  cleanup(() => {
    transfer.readers.delete(reader);
    discardConsumed();
    if (!transfer.readers.size) {
      scope.transfers.delete(src);
      void transfer.url?.then(url => { if (url?.startsWith("blob:")) URL.revokeObjectURL(url); }, () => {});
    }
  });

  function checkActive() {
    if (mediaScope() !== scope || !transfer.readers.size) throw new Error("Wallpaper was closed");
  }
  async function read(offset: number) {
    await waitForAppearanceWrite();
    checkActive();
    const part = await readThemeMedia(src, offset);
    checkActive();
    const valid = image ? ["image/png", "image/jpeg", "image/webp"].includes(part.mime)
      : part.mime === "video/mp4" || part.mime === "video/webm";
    if (!part.contentBase64 || !valid ||
        (part.nextOffset !== null && (!Number.isSafeInteger(part.nextOffset) || part.nextOffset <= offset))) {
      throw new Error("Invalid wallpaper media response");
    }
    return part;
  }
  async function next(offset: number) {
    checkActive();
    let pending = transfer.parts.get(offset);
    if (!pending) transfer.parts.set(offset, pending = read(offset));
    const part = await pending;
    checkActive();
    reader.offset = part.nextOffset ?? Infinity;
    discardConsumed();
    return part;
  }
  async function sharedUrl() {
    let offset = 0;
    if (platform.os !== "web") {
      const chunks: string[] = [];
      while (true) {
        const part = await read(offset);
        if (offset === 0 && (part.totalBytes ?? 0) > NATIVE_IMAGE_BYTES) {
          transfer.parts.set(0, Promise.resolve(part));
          return;
        }
        // Hosts send 384 KiB slices. Only the last one needs base64 padding.
        chunks.push(part.contentBase64);
        if (part.nextOffset === null) return "data:" + part.mime + ";base64," + chunks.join("");
        offset = part.nextOffset;
      }
    }
    const chunks: Uint8Array[] = [];
    while (true) {
      const part = await read(offset);
      chunks.push(Buffer.from(part.contentBase64, "base64"));
      if (part.nextOffset === null) return URL.createObjectURL(new Blob(chunks, { type: part.mime }));
      offset = part.nextOffset;
    }
  }
  return { next, url: () => transfer.url ??= sharedUrl() };
}
