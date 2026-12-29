import { expect, open, test } from "nsh/test";
import type { CustomTheme, Skin } from "../src/theme";
import { composerValue, createBackend, openSession, openSessionToolTab } from "./support";

const desktop = { width: 1440, height: 900, platform: "macos" as const };
const surface = { spacing: 32, mediaOpacity: 30, patternOpacity: 8 };
const pane = { ...surface, isLight: false, palette: {} };
const digest = "d".repeat(64);
const image = { kind: "image" as const, src: "skin-image:" + digest };
const video = { kind: "video" as const, src: "https://media.example.org/shared.webm" };
const decorated: Skin = {
  ...surface, workspaceMedia: image, pattern: "grid",
  navigation: { ...pane, pattern: "dots" }, auxiliary: { ...pane, corners: true },
};

function workspace(skin: Skin) {
  const theme: CustomTheme = { id: "custom-shared", label: "Shared", isLight: false, palette: {}, skin };
  const backend = createBackend();
  const invoke = backend.handlers["openbitfun.invoke"];
  const reads: string[] = [];
  backend.handlers["openbitfun.invoke"] = data => {
    const { action, request } = data as { action: string; request?: { path?: string } };
    if (action === "get_config") {
      if (request?.path === "appearance.selection") return { ok: true, value: theme.id };
      if (request?.path === "appearance.custom_themes") return { ok: true, value: [theme] };
      if (request?.path === "appearance.skin_image." + digest) {
        reads.push(request.path);
        return { ok: true, value: "data:image/png;base64," + btoa("pixels") };
      }
    }
    return invoke(data);
  };
  return { host: { handlers: backend.handlers }, reads };
}

test("a single wallpaper spans the session and both docks through panel moves and resizing", async () => {
  const { host, reads } = workspace(decorated);
  const app = await open("../App.tsx", { ...desktop, host });
  await openSession(app, "NSH skeleton");
  await app.type("composer", "Retain this draft");
  await openSessionToolTab(app, "files");
  await app.waitFor("aux-split-handle-right");
  await app.waitFor("id:skin-image-workspace");
  expect(app.layout("id:skin-image-workspace")?.width).toBe(desktop.width);
  for (const id of ["docked-sidebar", "shell-canvas", "primary-session-pane", "aux-pane-surface",
    "skin-backdrop-navigation", "skin-backdrop", "skin-backdrop-auxiliary"]) {
    expect(app.viewStyle("id:" + id)!.backgroundColor).toBeUndefined();
  }
  for (const suffix of ["-navigation", "", "-auxiliary"]) {
    expect(app.shows("id:skin-decoration" + suffix)).toBe(true);
    expect(app.shows("id:skin-image" + suffix)).toBe(false);
  }
  await app.drag("aux-split-handle-right", { x: -60, y: 0 });
  await app.press("aux-dock-toggle");
  await app.waitFor("aux-split-handle-bottom");
  expect(app.layout("id:skin-image-workspace")?.width).toBe(desktop.width);
  expect(reads.length).toBe(1);
  expect(composerValue(app)).toBe("Retain this draft");
  await app.press("Settings");
  await app.waitFor("id:skin-image-workspace", { state: "gone" });
  expect(app.viewStyle("id:shell-canvas")?.backgroundColor).not.toBeUndefined();
  expect(app.viewStyle("id:docked-sidebar")?.backgroundColor).not.toBeUndefined();
  expect(reads.length).toBe(1);
});

test("a workspace video needs one approval and is never duplicated by a dock without a pane skin", async () => {
  const { host } = workspace({ ...surface, workspaceMedia: video });
  const app = await open("../App.tsx", { ...desktop, host });
  await openSession(app, "NSH skeleton");
  await app.press("id:skin-allow-media");
  await app.waitFor("id:skin-video-workspace");
  await openSessionToolTab(app, "files");
  await app.waitFor("aux-split-handle-right");
  expect(app.viewStyle("id:aux-pane-header")?.backgroundColor).toBeUndefined();
  expect(app.shows("id:skin-video")).toBe(false);
  expect(app.shows("id:skin-video-navigation")).toBe(false);
  expect(app.shows("id:skin-video-auxiliary")).toBe(false);
  expect(app.layout("id:skin-video-workspace")?.width).toBe(desktop.width);
});

test("the phone retains a single image between the session list, chat, and fullscreen tools", async () => {
  const { host, reads } = workspace(decorated);
  const app = await open("../App.tsx", { width: 390, height: 844, platform: "ios", host });
  await app.waitFor("session-list-scene");
  await app.waitFor("id:skin-image-workspace");
  expect(app.layout("id:skin-image-workspace")?.width).toBe(390);
  await openSession(app, "NSH skeleton");
  await app.waitFor("id:skin-decoration");
  expect(app.shows("id:skin-image")).toBe(false);
  await app.press("id:session-tools-toggle");
  await app.waitFor("id:skin-decoration-auxiliary");
  expect(app.shows("id:skin-image-workspace")).toBe(true);
  expect(reads.length).toBe(1);
});

test("a phone conversation can authorize a shared external video", async () => {
  const { host } = workspace({ ...surface, workspaceMedia: video });
  const app = await open("../App.tsx", { width: 390, height: 844, platform: "ios", host });
  await openSession(app, "NSH skeleton");
  await app.waitFor("id:skin-allow-media");
  expect(app.shows("id:skin-video-workspace")).toBe(false);
  await app.press("id:skin-allow-media");
  await app.waitFor("id:skin-video-workspace");
  expect(app.shows("id:skin-video")).toBe(false);
});
