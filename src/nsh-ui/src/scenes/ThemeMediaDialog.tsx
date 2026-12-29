import { Picker, Text, View, signal } from "nsh";
import { entryDeviceId } from "../bridge";
import { fleetDeviceById } from "../fleetStore";
import { extensionOf, formatBytes, formatPercent } from "../format";
import { localizeHostError, tr } from "../i18n";
import { isRemotePeerContext, unnamedHostInline } from "../shared/deviceScope";
import { customThemes, palette, space, textStyle, type CustomTheme, type Skin, type SkinMediaRegion } from "../theme";
import { setCustomThemeMedia } from "../themeStore";
import { ModalDialog, pushToast } from "../ui/overlays";
import { Button, InlineBanner, SegmentedTabs } from "../ui/primitives";
import { ProgressBar } from "../ui/ProgressBar";

const regions = ["session", "navigation", "auxiliary"] as const;
const workspaceRegions = ["workspace", ...regions] as const;
const videos = ["mp4", "webm"];
const images = ["webp", "png", "jpg", "jpeg"];
const videoLimit = 32 * 1024 * 1024;
const imageLimit = 4 * 1024 * 1024;
const regionLabel = (region: SkinMediaRegion) => tr(region === "workspace" ? "settings.appearance.mediaWorkspace"
  : region === "session" ? "settings.appearance.mediaSession"
  : region === "navigation" ? "settings.appearance.mediaNavigation" : "settings.appearance.mediaAuxiliary");

/** Keep the picked File on the controller until Save. Switching regions discards the draft. */
export function ThemeMediaDialog(props: { theme: CustomTheme; onClose: () => void }) {
  const available = () => props.theme.canSetWorkspaceMedia === true ? workspaceRegions : regions;
  const region = signal<SkinMediaRegion>(available()[0]);
  const workspace = () => region() === "workspace";
  const draft = signal<File | null>(); // undefined = untouched, null = remove this region's media
  const picking = signal(false);
  const saving = signal(false);
  const progress = signal(0);
  const error = signal("");
  const busy = () => picking() || saving();
  const destination = () => fleetDeviceById(entryDeviceId() ?? "")?.name || unnamedHostInline();
  const media = (key: SkinMediaRegion = region()) => {
    if (key === "workspace") return props.theme.skin?.workspaceMedia;
    return (key === "session" ? props.theme.skin : props.theme.skin?.[key])?.media;
  };
  const sources = () => regions.filter(key => media(key) && media(key)?.src !== media("workspace")?.src);
  const description = () => {
    const file = draft();
    if (file) return file.name + " · " + formatBytes(file.size);
    if (file === null) return tr(workspace() ? "settings.appearance.mediaRestore" : "settings.appearance.mediaPendingClear");
    if (!media()) return tr("settings.appearance.mediaEmpty");
    return tr(media()?.kind === "video" ? "settings.appearance.mediaVideo" : "settings.appearance.mediaImage");
  };
  const pick = async () => {
    if (busy()) return;
    picking.set(true);
    error.set("");
    try {
      const [picked] = await Picker.pickFiles({
        multiple: false,
        filters: [{ name: props.theme.label + " · " + regionLabel(region()),
          extensions: [...videos, ...images] }],
        maxSize: videoLimit,
      });
      if (!picked) return;
      // A native file dialog may allow files outside the requested filters.
      // Keep those bytes on the controller. The host verifies the actual format.
      draft.set(undefined);
      const extension = extensionOf(picked.name);
      if (!picked.size || !(videos.includes(extension) || images.includes(extension))) {
        error.set(tr("settings.appearance.mediaUnsupported"));
        return;
      }
      if (!picked.file || picked.status !== "read" || picked.size > (images.includes(extension) ? imageLimit : videoLimit)) {
        error.set(tr("settings.appearance.mediaTooLarge"));
        return;
      }
      draft.set(picked.file);
    } catch (cause) {
      error.set(localizeHostError(cause) || tr("settings.appearance.mediaFailed"));
    } finally {
      picking.set(false);
    }
  };
  const save = async (value: File | Skin["media"] | null) => {
    if (busy() || value === undefined) return;
    const theme = props.theme;
    const selected = region();
    saving.set(true);
    progress.set(0);
    error.set("");
    try {
      await setCustomThemeMedia(theme, selected, value, progress.set);
      props.onClose();
      pushToast(tr(value ? "settings.appearance.mediaSaved" : "settings.appearance.mediaCleared",
        { name: theme.label, region: regionLabel(selected) }), "success");
    } catch (cause) {
      const message = [tr("settings.appearance.mediaFailed"), localizeHostError(cause)].join(" ").trim();
      if (customThemes()?.includes(theme)) error.set(message);
      else pushToast(message, "error");
    } finally {
      saving.set(false);
    }
  };
  return <ModalDialog open title={tr("settings.appearance.mediaTitle", { name: props.theme.label })}
    size="sm" hideCloseButton={busy()} closeOnEscape={!busy()} closeOnBackdropPress={false}
    onClose={() => { if (!busy()) props.onClose(); }}
    footer={<>
      <Button label={tr("common.cancel")} variant="secondary" testID="appearance-media-cancel"
        disabled={busy()} onPress={props.onClose} />
      <Button label={tr("common.save")} variant="primary" testID="appearance-media-save"
        disabled={busy() || draft() === undefined} loading={saving()} onPress={() => void save(draft())} />
    </>}>
    <View style={{ gap: space.md }}>
      <SegmentedTabs<SkinMediaRegion> fill disabled={busy()} value={region()} size={props.theme.canSetWorkspaceMedia ? "sm" : "md"}
        options={available().map(value => ({ value, label: regionLabel(value), testID: "appearance-media-" + value }))}
        onChange={value => { region.set(value); draft.set(undefined); error.set(""); }} />
      <If when={workspace() && draft() !== null}>
        <Text style={textStyle("body")}>{tr("settings.appearance.mediaWorkspaceHint")}</Text>
      </If>
      <If when={!workspace() && props.theme.canSetWorkspaceMedia && media("workspace")}>
        <InlineBanner tone="info" message={tr("settings.appearance.mediaCovered")} />
      </If>
      <Text style={textStyle("label")}>{description()}</Text>
      <View style={{ flexDirection: "row", alignItems: "center", flexWrap: "wrap", gap: space.sm }}>
        <Button leadingIcon="image" label={tr("configTransfer.chooseFile")} testID="appearance-media-pick"
          disabled={busy()} loading={picking()} onPress={() => void pick()} />
        <If when={media()}>
          <Button variant="ghost" tone="danger" label={tr("settings.appearance.mediaClear")}
            testID="appearance-media-clear" disabled={busy() || draft() === null}
            onPress={() => { draft.set(null); error.set(""); }} />
        </If>
      </View>
      <If when={workspace() && draft() === undefined && sources().length > 0}>
        <View style={{ gap: space.sm }}>
          <Text style={textStyle("label")}>{tr("settings.appearance.mediaReuseTitle")}</Text>
          <View style={{ flexDirection: "row", alignItems: "center", flexWrap: "wrap", gap: space.sm }}>
            <Each of={sources()} key={key => key}>
              {source => <Button leadingIcon={media(source())?.kind === "video" ? "play" : "image"}
                label={regionLabel(source())} accessibilityLabel={tr("settings.appearance.mediaReuse", { region: regionLabel(source()) })}
                testID={"appearance-media-reuse-" + source()} disabled={busy()} onPress={() => void save(media(source()))} />}
            </Each>
          </View>
        </View>
      </If>
      <If when={draft() !== null}>
        <Text style={textStyle("caption", { color: palette().textSecondary })}>{tr("settings.appearance.mediaFormats")}</Text>
        <If when={isRemotePeerContext(entryDeviceId())}
          else={<Text style={textStyle("caption", { color: palette().textSecondary })}>{tr("settings.appearance.mediaLocal")}</Text>}>
          <InlineBanner tone="info" message={tr("settings.appearance.mediaRemote", { device: destination() })} />
        </If>
      </If>
      <If when={saving() && Boolean(draft())}>
        <View testID="appearance-media-progress" style={{ gap: space.xs }}>
          <Text style={textStyle("caption")}>{formatPercent(progress())}</Text>
          <ProgressBar value={progress() * 100} accessibilityLabel={tr("common.save")} accessibilityValueText={formatPercent(progress())} />
        </View>
      </If>
      <If when={error()}>{message => <InlineBanner tone="danger" message={message()} />}</If>
    </View>
  </ModalDialog>;
}
