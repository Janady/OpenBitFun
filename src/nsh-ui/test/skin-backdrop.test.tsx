import { expect, open, test } from "nsh/test";
import { getAppearancePreset } from "../src/theme";

const scene = "./fixtures/skinBackdrop.tsx";

test("a failed backdrop image leaves the canvas, gradient and decoration in place", async () => {
  const app = await open(scene);
  await app.press("image");
  await app.waitFor("id:skin-image");
  expect(app.viewStyle("id:skin-image")?.opacity).toBe(0.25);
  await app.failImages("https://cdn.example.org/image.png");
  await app.waitFor("id:toast-message");
  expect(app.shows("id:skin-image")).toBe(false);
  expect(app.shows("id:skin-gradient")).toBe(true);
  expect(app.shows("id:skin-decoration")).toBe(true);
  expect(app.viewStyle("id:skin-backdrop")?.backgroundColor).toBe(getAppearancePreset("openbitfun-cyber").palette.canvas + "ff");
  await app.press("video");
  await app.waitFor("id:skin-video");
});

test("wallpaper motion follows the selected skin and lifecycle, thumbnails never mount media", async () => {
  const app = await open(scene);
  await app.waitFor("id:skin-motion-scan");
  await app.press("video");
  await app.waitFor("id:skin-video");
  expect(app.shows("id:skin-image")).toBe(false);
  expect(app.shows("id:skin-motion-particles")).toBe(true);
  await app.setLifecycle("background");
  expect(app.shows("id:skin-motion-particles")).toBe(false);
  await app.setLifecycle("active");
  await app.waitFor("id:skin-motion-particles");
  await app.press("dots");
  expect(app.shows("id:skin-video")).toBe(false);
  expect(app.shows("id:skin-motion-pulse")).toBe(true);
  await app.press("lines");
  expect(app.shows("id:skin-motion-pulse")).toBe(false);
  await app.press("preview");
  expect(app.layout("id:skin-backdrop-preview")?.height).toBe(54);
  expect(app.shows("id:skin-gradient")).toBe(true);
  expect(app.shows("id:skin-image")).toBe(false);
  expect(app.shows("id:skin-motion-scan")).toBe(false);
  await app.press("off");
  expect(app.shows("id:skin-decoration")).toBe(false);
});

test("reduced motion keeps still artwork and patterns while skipping video and effects", async () => {
  const app = await open(scene, { reducedMotion: true });
  await app.press("image");
  await app.waitFor("id:skin-image");
  expect(app.shows("id:skin-motion-scan")).toBe(false);
  await app.press("video");
  expect(app.shows("id:skin-video")).toBe(false);
  expect(app.shows("id:skin-motion-particles")).toBe(false);
  expect(app.shows("id:skin-decoration")).toBe(true);
});
