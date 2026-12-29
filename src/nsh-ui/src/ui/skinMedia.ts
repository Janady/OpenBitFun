import { Buffer } from "buffer";
import { cleanup, computed, signal, type Signal } from "nsh";
import { getEntryConfig, readThemeVideo } from "../api";
import { backendConnection, entryDeviceId } from "../bridge";
import { tr } from "../i18n";
import { waitForAppearanceWrite } from "../themeStore";
import { pushToast } from "./overlays";

interface SharedImage {
  url: Signal<string | undefined>;
  users: number;
}

// The same URL can appear in several panes. An approval (or dismissal) is
// local to that exact URL, connection and entry, never synced with the skin.
export const mediaScope = computed(() => ({
  connection: backendConnection(),
  entry: entryDeviceId(),
  decisions: signal<ReadonlyMap<string, boolean>>(new Map()),
  videos: new Map<string, SharedVideo>(),
  images: new Map<string, SharedImage>(),
}));

/** Only mounted panes hold the selected image. Share both the pending transfer
 * and its result until the last consumer unmounts. Late replies are discarded. */
export function useWallpaper(src: string) {
  const scope = mediaScope();
  let record = scope.images.get(src);
  if (!record) {
    const image: SharedImage = { users: 0, url: signal<string>() };
    record = image;
    scope.images.set(src, image);
    const visible = () => image.users > 0 && mediaScope() === scope;
    void waitForAppearanceWrite()
      .then(async () => {
        if (!visible()) return;
        const value = await getEntryConfig("appearance.skin_image." + src.slice("skin-image:".length));
        if (!visible()) return;
        if (typeof value !== "string" || !/^data:image\/(png|jpeg|webp);base64,/.test(value)) {
          throw new Error("Invalid wallpaper response");
        }
        image.url.set(value);
      }).catch(() => {
        if (visible()) pushToast(tr("settings.appearance.skinMediaUnavailable"), "warning");
      });
  }
  const shared = record;
  shared.users++;
  cleanup(() => {
    if (--shared.users === 0) scope.images.delete(src);
  });
  return shared.url;
}

type VideoPart = Awaited<ReturnType<typeof readThemeVideo>>;
interface SharedVideo {
  readers: Set<{ offset: number }>;
  parts: Map<number, Promise<VideoPart>>;
  url?: Promise<string>;
}

/** A browser can share one object URL between panes. On native each isolated
 * player pulls its next part after consuming the previous one. Retain only
 * parts another mounted pane still needs, never a concatenated data URL. */
export function useSkinVideo(src: string) {
  const scope = mediaScope();
  const video: SharedVideo = scope.videos.get(src) ?? { readers: new Set(), parts: new Map() };
  scope.videos.set(src, video);
  const reader = { offset: 0 };
  video.readers.add(reader);

  function discardConsumed() {
    const consumed = Math.min(...Array.from(video.readers, item => item.offset));
    for (const offset of video.parts.keys()) if (offset < consumed) video.parts.delete(offset);
  }
  cleanup(() => {
    video.readers.delete(reader);
    discardConsumed();
    if (!video.readers.size) {
      scope.videos.delete(src);
      void video.url?.then(url => URL.revokeObjectURL(url), () => {});
    }
  });

  function checkActive() {
    if (mediaScope() !== scope || !video.readers.size) throw new Error("Wallpaper was closed");
  }
  async function read(offset: number) {
    await waitForAppearanceWrite();
    checkActive();
    const part = await readThemeVideo(src, offset);
    checkActive();
    if (!part.contentBase64 || (part.mime !== "video/mp4" && part.mime !== "video/webm") ||
        (part.nextOffset !== null && (!Number.isSafeInteger(part.nextOffset) || part.nextOffset <= offset))) {
      throw new Error("Invalid wallpaper video response");
    }
    return part;
  }
  async function next(offset: number) {
    checkActive();
    let pending = video.parts.get(offset);
    if (!pending) video.parts.set(offset, pending = read(offset));
    const part = await pending;
    checkActive();
    reader.offset = part.nextOffset ?? Infinity;
    discardConsumed();
    return part;
  }
  async function browserUrl() {
    const chunks: Uint8Array[] = [];
    let offset = 0;
    while (true) {
      const part = await read(offset);
      chunks.push(Buffer.from(part.contentBase64, "base64"));
      if (part.nextOffset === null) return URL.createObjectURL(new Blob(chunks, { type: part.mime }));
      offset = part.nextOffset;
    }
  }
  return { next, url: () => video.url ??= browserUrl() };
}
