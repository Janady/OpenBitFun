import { expect, open, test } from "nsh/test";
import type { CustomTheme } from "../src/theme";
import { createBackend } from "./support";

const base: CustomTheme = {
  id: "custom-forest", label: "Forest", isLight: false, palette: {}, canImportLocalMedia: true, canSetIcons: true,
};
const setup = async () => {
  const backend = createBackend();
  const local: unknown[] = [];
  const edits: unknown[] = [];
  let theme = base;
  const file = "C:\\Private\\cog.ICO";
  const icon = { src: "skin-icon:" + "a".repeat(64) };
  const app = await open("./fixtures/nativeApp.tsx", {
    width: 1440, height: 900, platform: "windows", host: { handlers: {
      "openbitfun.wireReady": () => JSON.stringify({ version: "9.8.7", platform: "windows", dataDir: null }),
      "openbitfun.wirePickFileDialog": () => JSON.stringify(file),
      "openbitfun.wireInvoke": async (data: unknown) => {
        const { command, argsJson } = data as { command: string; argsJson: string };
        const args = JSON.parse(argsJson);
        const req = args.request;
        if (command === "get_config" && req?.path === "appearance.custom_themes") return JSON.stringify([theme]);
        if (command === "get_config" && req?.path === "appearance.selection") return JSON.stringify("openbitfun-light");
        if (command === "theme_media_local") {
          local.push(req);
          return JSON.stringify(icon.src);
        }
        if (command === "product_control_invoke" && req.action === "get") {
          return JSON.stringify({ capability: { options: [{ id: "theme-icon",
            valueSchema: { properties: { name: { enum: ["plus", "settings"] } } } }] } });
        }
        if (command === "product_control_invoke" && req.optionId === "theme-icon") {
          edits.push(req.value);
          theme = req.value.clear ? base : { ...base, id: "custom-updated", skin: {
            spacing: 36, patternOpacity: 8, mediaOpacity: 25, navigation: {
              spacing: 36, patternOpacity: 8, mediaOpacity: 25, palette: {}, isLight: false, icons: { settings: icon },
            },
          } };
          return JSON.stringify({ configured: true, effectiveValue: { id: "openbitfun-light", themeId: theme.id } });
        }
        const result = await backend.handlers["openbitfun.invoke"]({ action: command, ...args }) as {
          ok: boolean; value?: unknown; error?: string;
        };
        if (!result.ok) throw new Error(result.error);
        return JSON.stringify(result.value ?? null);
      },
    } },
  });
  await app.press("Settings");
  await app.press("nav-settings-page-appearance");
  return { app, local, edits, file, icon };
};

test("a native icon draft imports only on save and resets one pane without applying the inactive theme", async () => {
  const { app, local, edits, file, icon } = await setup();
  const edit = "id:appearance-icons-" + base.id;
  const pick = "id:appearance-icon-pick";
  const save = "id:appearance-icon-save";
  await app.press(edit);
  await app.press(pick);
  await app.waitFor("cog.ICO");
  expect(app.shows(file)).toBe(false);
  expect(local).toEqual([]);
  await app.press("id:appearance-icon-navigation");
  expect(app.enabled(save)).toBe(false);
  const chooseSettings = async () => {
    await app.press("id:appearance-icon-name");
    await app.press("appearance-icon-name-settings");
  };
  await chooseSettings();
  await app.press(pick);
  await app.press(save);
  await app.waitFor("id:appearance-icons-custom-updated");
  expect(local).toEqual([{ action: "importIcon", path: file }]);
  expect(edits).toEqual([{ id: base.id, region: "navigation", name: "settings", icon }]);
  await app.press("id:appearance-icons-custom-updated");
  await app.press("id:appearance-icon-navigation");
  await chooseSettings();
  await app.press("id:appearance-icon-reset");
  await app.press(save);
  await app.waitFor(edit);
  expect(edits[1]).toEqual({ id: "custom-updated", region: "navigation", name: "settings", clear: true });
  expect(app.storage()["openbitfun.nsh.appearance-id.v1"]).toBe("openbitfun-light");
  expect(local.length).toBe(1);
});
