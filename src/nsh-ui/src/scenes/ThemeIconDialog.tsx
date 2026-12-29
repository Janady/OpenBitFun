import { cleanup, computed, signal, Text, View } from "nsh";
import { entryThemeIconNames } from "../api";
import { pickLocalThemeFile } from "../bridge";
import { basename, extensionOf } from "../format";
import { localizeHostError, tr } from "../i18n";
import { customThemes, space, textStyle, type CustomTheme, type SkinRegion } from "../theme";
import { setCustomThemeIcon } from "../themeStore";
import { isIconName, type IconName } from "../ui/icons";
import { ModalDialog, pushToast, SelectDropdown } from "../ui/overlays";
import { Button, InlineBanner, SegmentedTabs } from "../ui/primitives";

const extensions = ["svg", "ico", "png"];

/** An icon draft owns only its native picker result. Never forward a local path to a peer. */
export function ThemeIconDialog(props: { theme: CustomTheme; onClose: () => void }) {
  const region = signal<SkinRegion>("session");
  const names = signal<IconName[]>([]);
  const selected = signal<IconName>();
  const draft = signal<string | null>();
  const saving = signal(false);
  const picking = signal(false);
  const error = signal("");
  const busy = () => saving() || picking();
  const current = () => {
    const name = selected();
    const area = region();
    return name && (area === "session" ? props.theme.skin : props.theme.skin?.[area])?.icons?.[name];
  };
  const reset = () => { draft.set(undefined); error.set(""); };
  let mounted = true;
  cleanup(() => { mounted = false; });
  const load = async () => {
    error.set("");
    try {
      const items = (await entryThemeIconNames()).filter(isIconName);
      if (!mounted) return;
      if (!items.length) {
        error.set(tr("settings.appearance.iconsUnavailable"));
        return;
      }
      names.set(items);
      selected.set(items.find(icon => props.theme.skin?.icons?.[icon]) ?? items[0]);
    } catch (cause) {
      if (mounted) error.set(localizeHostError(cause) || tr("settings.appearance.iconsUnavailable"));
    }
  };
  void load();
  const options = computed(() => names().map(value => ({
    value, icon: value, label: value, accessibilityLabel: "appearance-icon-name-" + value,
  })));
  const pick = async () => {
    if (busy() || !selected()) return;
    picking.set(true);
    error.set("");
    try {
      const path = await pickLocalThemeFile(tr("settings.appearance.iconPick"), extensions);
      if (!mounted || !path) return;
      if (!extensions.includes(extensionOf(path))) {
        draft.set(undefined);
        error.set(tr("settings.appearance.iconFormat"));
        return;
      }
      draft.set(path);
    } catch (cause) {
      if (mounted) error.set(localizeHostError(cause) || tr("settings.appearance.mediaReadFailed"));
    } finally {
      if (mounted) picking.set(false);
    }
  };
  const save = async () => {
    const theme = props.theme;
    const name = selected();
    const path = draft();
    if (busy() || !name || path === undefined) return;
    saving.set(true);
    error.set("");
    try {
      await setCustomThemeIcon(theme, region(), name, path);
      props.onClose();
      pushToast(tr("settings.appearance.iconSaved", { name }), "success");
    } catch (cause) {
      const message = [tr("settings.appearance.iconFailed"), localizeHostError(cause)].join(" ").trim();
      if (mounted && customThemes()?.includes(theme)) error.set(message);
      else pushToast(message, "error");
    } finally {
      if (mounted) saving.set(false);
    }
  };
  return <ModalDialog open title={tr("settings.appearance.iconTitle", { name: props.theme.label })}
    size="sm" hideCloseButton={busy()} closeOnEscape={!busy()} closeOnBackdropPress={false}
    onClose={() => { if (!busy()) props.onClose(); }}
    footer={<>
      <Button label={tr("common.cancel")} variant="secondary" disabled={busy()} onPress={props.onClose} />
      <Button label={tr("common.save")} variant="primary" testID="appearance-icon-save"
        disabled={busy() || draft() === undefined} loading={saving()} onPress={() => void save()} />
    </>}>
    <View style={{ gap: space.md }}>
      <SegmentedTabs<SkinRegion> fill value={region()} disabled={busy()}
        options={[
          { value: "session", label: tr("settings.appearance.mediaWorkspace"), testID: "appearance-icon-global" },
          { value: "navigation", label: tr("settings.appearance.mediaNavigation"), testID: "appearance-icon-navigation" },
          { value: "auxiliary", label: tr("settings.appearance.mediaAuxiliary"), testID: "appearance-icon-auxiliary" },
        ]} onChange={value => { region.set(value); reset(); }} />
      <If when={names().length > 0} else={
        <If when={error()} else={<Text style={textStyle("body")}>{tr("common.loading")}</Text>}>
          <Button label={tr("common.retry")} onPress={() => void load()} />
        </If>
      }>
        <SelectDropdown<IconName> value={selected()} options={options()} fullWidth searchable disabled={busy()}
          testID="appearance-icon-name" accessibilityLabel={tr("settings.appearance.iconPick")}
          onChange={name => { selected.set(name); reset(); }} />
        <Text style={textStyle("body")}>{draft() === null ? tr("settings.appearance.iconRestorePending")
          : draft() ? basename(draft()!) : tr("settings.appearance.iconHint")}</Text>
        <View style={{ flexDirection: "row", flexWrap: "wrap", gap: space.sm }}>
          <Button leadingIcon="image" label={tr("configTransfer.chooseFile")} testID="appearance-icon-pick"
            disabled={busy()} loading={picking()} onPress={() => void pick()} />
          <If when={current()}>
            <Button label={tr("settings.appearance.iconRestore")} testID="appearance-icon-reset"
              variant="ghost" disabled={busy()} onPress={() => { error.set(""); draft.set(null); }} />
          </If>
        </View>
      </If>
      <If when={error()}>{reason => <InlineBanner tone="danger" message={reason()} />}</If>
    </View>
  </ModalDialog>;
}
