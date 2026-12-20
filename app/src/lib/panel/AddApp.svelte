<script lang="ts">
  import { tick } from "svelte";
  import { t } from "#lib/i18n.ts";
  import { appMeta } from "#lib/catalog.ts";
  import { appDescription, appName, dataOnlyInKonak, formatBytes, type AppInfo, type Failure, type HostInfo, type InstallChoices, type KeptApp, type Manifest, type Op } from "./api";
  import AfreshDialog from "./AfreshDialog.svelte";
  import AppTile from "./AppTile.svelte";
  import FailureNote from "./FailureNote.svelte";
  import Icon from "./Icon.svelte";
  import InstallWizard from "./wizard/InstallWizard.svelte";
  import { memoryStatus } from "./wizard/pages";

  let {
    catalog,
    apps,
    kept,
    keptFailed,
    onretrykept,
    busy,
    failed,
    host,
    hostFailed,
    networkCategory,
    portSuffix,
    focus,
    onfocused,
    oninstall,
    onforget,
    onopen,
    ondismiss,
  }: {
    catalog: Manifest[];
    apps: AppInfo[];
    /** Apps removed with their data kept (`kept_apps`). */
    kept: KeptApp[];
    /** `kept_apps` failed: the cards cannot tell which apps have data kept. */
    keptFailed: boolean;
    onretrykept: () => void;
    busy: Record<string, Op>;
    failed: Record<string, Failure>;
    host: HostInfo | null;
    /** `host_info` failed before it ever answered. */
    hostFailed: boolean;
    networkCategory: string | null;
    portSuffix: string;
    /** An app to show in the install panel, e.g. one an AI agent's approved install is downloading. */
    focus: string | null;
    /** Called once the focus was applied, so a later visit opens the page normally. */
    onfocused: () => void;
    oninstall: (id: string, choices: InstallChoices) => Promise<void>;
    /** "Start afresh" confirmed: delete what Konak kept of the app. */
    onforget: (id: string) => void;
    onopen: (id: string) => void;
    ondismiss: (id: string) => void;
  } = $props();

  const categoryOf = (id: string) => appMeta[id]?.category;
  /** The categories in panel order, each once. */
  const categories = ["all", ...new Set(Object.values(appMeta).sort((a, b) => a.order - b.order).map((m) => m.category))];
  let filter = $state("all");
  let picked = $state<string | null>(null);
  let aside = $state<HTMLElement>();
  /** The app whose install wizard is open. */
  let wizard = $state<Manifest | null>(null);
  /** The app whose "Start afresh" confirmation is open. */
  let afreshFor = $state<KeptApp | null>(null);
  // Show the focused app's install panel, scrolled into view: it wraps below the cards in a narrow window.
  $effect(() => {
    if (!focus) return;
    picked = focus;
    onfocused();
    tick().then(() => aside?.scrollIntoView({ block: "nearest" }));
  });

  const isInstalled = (id: string) => apps.some((a) => a.id === id);
  const keptOf = (id: string) => (isInstalled(id) ? undefined : kept.find((k) => k.id === id));
  /** From the card or the wizard's kept-folder page; the wizard closes so the dialog is on top. The
   *  wizard's kept `folders` stand in when the kept list could not be read or is out of date. */
  function askAfresh(id: string, folders: string[] = []) {
    wizard = null;
    const k = keptOf(id);
    afreshFor = { id, folders: folders.length ? folders : (k?.folders ?? []), default_folders: k?.default_folders ?? [] };
  }
  let shown = $derived(catalog.filter((m) => filter === "all" || categoryOf(m.id) === filter));
  // Until the user picks one, the first app that is not installed yet.
  let pick = $derived(catalog.find((m) => m.id === picked) ?? catalog.find((m) => !isInstalled(m.id)) ?? catalog[0]);

  /** `ok`: true met, false refused, "caution" allowed with a warning (as the wizard shows it), null unknown. */
  type Req = { ok: boolean | "caution" | null; title: string; detail: string };
  let reqs = $derived.by((): Req[] => {
    if (!pick) return [];
    // The wizard's rule (`memoryStatus`): refused only when the PC itself is short.
    const memory = memoryStatus(pick, host, hostFailed);
    const total = formatBytes((memory === "low" ? host?.pc_memory_bytes : host?.memory?.total_bytes) ?? 0);
    const list: Req[] = [
      {
        ok: memory === "fits" ? true : memory === "low" ? false : memory === "wsl_short" ? "caution" : null,
        title: t("panel.add.req_memory", { amount: formatBytes(pick.min_ram_mb * 1_048_576) }),
        detail: t(`panel.add.req_memory_${memory === "fits" ? "ok" : memory}`, { total }),
      },
      {
        ok: networkCategory === null ? null : networkCategory !== "Public",
        title: t("panel.add.req_network"),
        detail: networkCategory === "Public" ? t("panel.add.req_network_public") : t("panel.add.req_network_ok"),
      },
    ];
    if (pick.https) list.push({ ok: true, title: t("panel.add.req_https"), detail: t("panel.add.req_https_detail") });
    return list;
  });

  const reqTone = (ok: Req["ok"]) => (ok === null ? "bg-muted/15 text-muted" : ok === "caution" ? "bg-warn/15 text-warn" : ok ? "bg-ok-bg text-ok" : "bg-error-bg text-error");
</script>

<section aria-labelledby="add-title" class="mx-auto flex w-full max-w-[1320px] flex-col gap-5">
  <div class="flex flex-col gap-1.5">
    <h1 id="add-title" class="text-[26px] font-bold tracking-tight">{t("panel.add.title")}</h1>
    <p class="max-w-[640px] text-muted">{t("panel.add.intro")}</p>
  </div>

  {#if keptFailed}
    <div role="alert" class="flex flex-wrap items-center gap-3 rounded-md border border-error-border bg-error-bg px-3.5 py-2.5 text-sm">
      <span class="flex-1">{t("panel.add.kept_failed")}</span>
      <button type="button" class="btn" onclick={onretrykept}>{t("panel.add.kept_retry")}</button>
    </div>
  {/if}

  <div role="group" aria-label={t("panel.add.filter")} class="flex flex-wrap gap-2">
    {#each categories as c (c)}
      <button
        type="button"
        aria-pressed={filter === c}
        onclick={() => (filter = c)}
        class="inline-flex min-h-8 items-center rounded-full border px-3 text-xs font-medium focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-link {filter === c
          ? 'border-text bg-text text-surface'
          : 'border-control text-text-2 hover:bg-raised'}">{t(`panel.category.${c}`)}</button
      >
    {/each}
  </div>

  <div class="flex flex-wrap items-start gap-6">
    <ul class="grid min-w-0 flex-[999_1_560px] grid-cols-[repeat(auto-fill,minmax(250px,1fr))] gap-4">
      {#each shown as m (m.id)}
        <li class="flex">
          <button
            type="button"
            aria-pressed={pick?.id === m.id}
            onclick={() => (picked = m.id)}
            class="flex w-full min-w-0 flex-col gap-3 rounded-xl border bg-panel p-[18px] text-left shadow-card hover:border-control-hover focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-link {pick?.id === m.id
              ? 'border-accent ring-1 ring-accent'
              : 'border-border'}"
          >
            <span class="flex w-full items-center gap-3">
              <AppTile id={m.id} />
              <span class="flex min-w-0 flex-1 flex-col">
                <span class="text-[15px] font-semibold">{appName(m.id)}</span>
                <span class="text-xs text-muted">{t(`panel.category.${categoryOf(m.id) ?? "all"}`)}</span>
              </span>
              {#if isInstalled(m.id)}
                <span class="rounded-full bg-ok-bg px-2 py-0.5 text-[11px] font-semibold text-ok">{t("panel.add.installed")}</span>
              {:else if busy[m.id] === "install"}
                <span class="rounded-full bg-accent/15 px-2 py-0.5 text-[11px] font-semibold text-link">{t("panel.busy.install")}</span>
              {:else if keptOf(m.id)}
                <span class="rounded-full bg-raised px-2 py-0.5 text-[11px] font-semibold text-text-2">{t("panel.add.kept_badge")}</span>
              {/if}
            </span>
            <span class="min-h-[38px] text-[13px] text-text-2">{appDescription(m.id) ?? ""}</span>
            <span class="flex flex-wrap gap-1.5 text-xs text-text-2">
              <span class="rounded-md bg-raised px-2 py-0.5">{t("panel.add.needs", { amount: formatBytes(m.min_ram_mb * 1_048_576) })}</span>
              {#if m.https}<span class="rounded-md bg-raised px-2 py-0.5">HTTPS</span>{/if}
            </span>
          </button>
        </li>
      {/each}
    </ul>

    {#if pick}
      <aside bind:this={aside} aria-labelledby="install-title" class="flex min-w-0 flex-[1_1_340px] flex-col gap-[18px] rounded-2xl border border-control bg-chrome p-5 shadow-card">
        <div class="flex items-center gap-3.5">
          <AppTile id={pick.id} size="lg" />
          <div class="flex min-w-0 flex-col">
            <p class="label-caps">{t("panel.add.install_label")}</p>
            <h2 id="install-title" class="text-xl font-bold">{appName(pick.id)}</h2>
          </div>
        </div>

        {#if failed[pick.id]}
          <FailureNote failure={failed[pick.id]} ondismiss={() => ondismiss(pick.id)} />
        {/if}

        {#if isInstalled(pick.id)}
          <p class="rounded-[10px] bg-raised px-3.5 py-3 text-[13px] text-text-2">{t("panel.add.already", { name: appName(pick.id) })}</p>
          <button type="button" class="btn" onclick={() => onopen(pick.id)}>{t("panel.add.go_to_app")}</button>
        {:else if busy[pick.id] === "install"}
          <div role="status" class="flex flex-col gap-3">
            <p class="text-[13px]">{t("install.running")}</p>
            <div class="h-1.5 overflow-hidden rounded-full bg-border"><div class="h-full w-1/3 animate-pulse rounded-full motion-reduce:animate-none bg-accent"></div></div>
            <p class="text-xs text-muted">{t("panel.add.install_wait")}</p>
          </div>
        {:else if busy[pick.id] === "forget_kept"}
          <p role="status" class="text-[13px]">{t("panel.busy.forget_kept")}</p>
        {:else}
          {#if keptOf(pick.id)}
            {const id = $derived(pick.id)}
            <div class="flex flex-col items-start gap-2 rounded-[10px] bg-raised px-3.5 py-3">
              <p class="text-[13px] font-semibold">{t("panel.add.kept_badge")}</p>
              <p class="text-[13px] text-text-2">{t("panel.add.kept_note", { name: appName(id) })}</p>
              <button type="button" class="btn" disabled={!!busy[id]} onclick={() => askAfresh(id)}>{t("panel.add.afresh")}</button>
            </div>
          {/if}
          <dl class="flex flex-col gap-1">
            <dt class="text-[13px] font-medium">{t("panel.rename.label")}</dt>
            <dd class="font-mono text-[13px]">{pick.default_name}.local{portSuffix}</dd>
            <dd class="text-xs text-muted">{t("panel.add.name_later")}</dd>
          </dl>
          <div class="flex flex-col">
            <h3 class="label-caps mb-1.5">{t("panel.add.before")}</h3>
            <ul>
              {#each reqs as r (r.title)}
                <li class="flex items-start gap-2.5 border-b border-border-soft py-2 last:border-0">
                  <span class="mt-px inline-flex size-5 shrink-0 items-center justify-center rounded-full {reqTone(r.ok)}">
                    <Icon name={r.ok === false || r.ok === "caution" ? "warn" : "check"} size={12} stroke={3} />
                  </span>
                  <span class="flex min-w-0 flex-col">
                    <span class="text-[13px] font-medium">{r.title}</span>
                    <span class="text-xs text-muted">{r.detail}</span>
                  </span>
                </li>
              {/each}
            </ul>
          </div>
          <button type="button" class="btn-primary min-h-11 text-sm font-semibold" disabled={!!busy[pick.id]}
            onclick={() => {
              // Keep this app in the panel after it stops being "the first one not installed".
              picked = pick.id;
              wizard = pick;
            }}
            >{t("panel.catalog.install_label", { name: appName(pick.id) })}</button
          >
        {/if}
      </aside>
    {/if}
  </div>
</section>

{#if wizard}
  {const id = $derived(wizard.id)}
  <InstallWizard
    entry={wizard}
    {apps}
    {host}
    {hostFailed}
    {portSuffix}
    busy={busy[id]}
    failure={failed[id]}
    oninstall={(choices) => oninstall(id, choices)}
    ondismiss={() => ondismiss(id)}
    onclose={() => (wizard = null)}
    onafresh={(folders) => askAfresh(id, folders)}
  />
{/if}

<AfreshDialog
  kept={afreshFor}
  name={afreshFor ? appName(afreshFor.id) : ""}
  ownData={dataOnlyInKonak(catalog.find((m) => m.id === afreshFor?.id))}
  onclose={() => (afreshFor = null)}
  onconfirm={() => {
    if (afreshFor) onforget(afreshFor.id);
    afreshFor = null;
  }}
/>
