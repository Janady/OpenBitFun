import { computed, Text, untracked, View } from "nsh";
import { tr } from "../i18n";
import { regionPalette, regionSkin, resolvedAppearanceId, space, textStyle, type Skin, type SkinRegion } from "../theme";
import { motionReduced } from "./motion";
import { mediaScope, useWallpaper } from "./skinMedia";
import { Button } from "./primitives";
import { SkinBackdrop } from "./SkinBackdrop";

function externalSource(region: SkinRegion): string {
  const media = regionSkin(region)?.media;
  if (!media?.src.startsWith("https://") || (media.kind === "video" && motionReduced())) return "";
  return media.src;
}

export function externalSkinHost(region: SkinRegion = "session"): string {
  const url = externalSource(region);
  return url ? new URL(url).hostname : "";
}

export function skinMediaAllowed(region: SkinRegion = "session"): boolean {
  return mediaScope().decisions().get(externalSource(region)) === true;
}

export function allowSkinMedia(allowed: boolean, region: SkinRegion = "session"): void {
  const url = externalSource(region);
  if (url) mediaScope().decisions.update(choices => new Map(choices).set(url, allowed));
}

export function SkinMediaPrompt(props: { region?: SkinRegion } = {}) {
  const region = () => props.region ?? "session";
  const pane = () => region() !== "session";
  const suffix = () => pane() ? "-" + region() : "";
  const pending = () => {
    const url = externalSource(region());
    return url && !mediaScope().decisions().has(url) ? externalSkinHost(region()) : "";
  };
  return <If when={pending()}>
    {host => {
      const show = () => tr("settings.appearance.showSkinMedia", { host: host() });
      return <View style={{ flexDirection: "row", flexWrap: "wrap", justifyContent: "center", gap: space.sm, padding: space.sm }}>
        <If when={pane()}>
          <Text style={{ ...textStyle("caption", { color: regionPalette(region()).text }), width: "100%", textAlign: "center" }}>
            {show()}
          </Text>
        </If>
        <Button label={pane() ? tr("common.show") : show()} accessibilityLabel={show()} style={{ maxWidth: "100%" }}
          testID={"skin-allow-media" + suffix()} onPress={() => allowSkinMedia(true, region())} />
        <Button label={tr(pane() ? "common.hide" : "settings.appearance.hideSkinMedia")} variant="ghost"
          accessibilityLabel={tr("settings.appearance.hideSkinMedia")}
          testID={"skin-hide-media" + suffix()} onPress={() => allowSkinMedia(false, region())} />
      </View>;
    }}
  </If>;
}

function SelectedBackdrop(props: { skin: Skin; region: SkinRegion }) {
  const src = props.skin.media?.src;
  const image = src?.startsWith("skin-image:") ? useWallpaper(src) : undefined;
  const resolved = computed<Skin>(() => {
    const skin = props.skin;
    if (!skin.media || skin.media.src.startsWith("skin-video:")) return skin;
    const pixels = image?.();
    if (pixels) return { ...skin, media: { kind: "image", src: pixels } };
    return skinMediaAllowed(props.region) ? skin : { ...skin, media: undefined };
  });
  return <SkinBackdrop region={props.region} skin={resolved()} colors={regionPalette(props.region)} />;
}

/** The session canvas is shared across split views. A pane owns only its own
 * backdrop, even when its controls inherit the session's shape and font. */
export function SessionSkin(props: { region?: SkinRegion } = {}) {
  const region = () => props.region ?? "session";
  // A change of entry can precede the replacement of the theme catalog. Never
  // take the old theme's digest to the new entry while its settings load.
  const selection = computed(() => ({ skin: regionSkin(region()), scope: untracked(mediaScope) }));
  const source = computed(() => selection().skin?.media?.src);
  const key = computed(() => ({ region: region(), source: source(), id: resolvedAppearanceId() }));
  const layers = () => {
    const { skin, scope } = selection();
    return skin && scope === mediaScope() ? [{ skin, key: key() }] : [];
  };
  return <Each of={layers()} key={item => item.key}>
    {item => <SelectedBackdrop skin={item().skin} region={item().key.region} />}
  </Each>;
}
