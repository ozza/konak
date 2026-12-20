<script lang="ts">
  import { t } from "#lib/i18n.ts";
  import { appName, type ErrorText, type Manifest, type Storage } from "../api";
  import { appText, libraryName } from "./pages";

  // Libraries are Konak's shared folders: the wizard says where it is and what the app does with
  // it; Konak has no way to change a library's folder yet.
  // `path` is null while Konak looks it up, and stays null when that failed (`loadError`) or gave no
  // folder for this entry (`loaded`): the page then says so instead of waiting.
  let { entry, storage, path, loaded, loadError }: { entry: Manifest; storage: Storage; path: string | null; loaded: boolean; loadError: ErrorText | null } = $props();

  const uid = $props.id();
  const app = $derived(appName(entry.id));
  const folder = $derived(libraryName(storage.library));
  const generic = $derived(storage.access === "rw" ? "library.what_rw" : "library.what_ro");
</script>

<p class="text-sm">{appText(entry.id, `library.${storage.library}`, generic, { app, folder })}</p>

<section class="flex flex-col gap-1.5 rounded-md border border-border bg-surface p-3" aria-labelledby="{uid}-where">
  <h4 id="{uid}-where" class="label-caps">{t("panel.wizard.library.where")}</h4>
  {#if path}
    <p class="font-mono text-[13px] break-all">{path}</p>
  {:else if loaded}
    <p class="text-[13px] text-error" role="alert">{t("panel.wizard.library.unknown")} {loadError?.message ?? loadError?.details ?? ""}</p>
  {:else}
    <p class="font-mono text-[13px]">…</p>
  {/if}
  <p class="text-[13px] text-text-2">{storage.access === "rw" ? t("panel.wizard.library.access_rw", { app }) : t("panel.wizard.library.access_ro", { app })}</p>
</section>

<ul class="flex list-disc flex-col gap-1 pl-5 text-sm">
  <li>{t("panel.wizard.library.shared", { app, folder })}</li>
  <li>{t("panel.wizard.library.add_files", { folder })}</li>
  <li>{t("panel.wizard.library.fixed")}</li>
</ul>
