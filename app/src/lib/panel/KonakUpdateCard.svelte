<script lang="ts">
  import { invoke } from "@tauri-apps/api/core";
  import { locale, t } from "#lib/i18n.ts";
  import { errorText, type KonakUpdate } from "./api";

  // Konak's own version and update (`konak_update_status`, kept current by the panel through the
  // `konak-update` event). "Install now" returns only when it failed: on success Konak exits and
  // the installer starts it again.
  let { status }: { status: KonakUpdate | null } = $props();

  let checking = $state(false);
  let failure = $state<string | null>(null);

  const when = (unix: number) => new Date(unix * 1000).toLocaleString(locale, { dateStyle: "medium", timeStyle: "short" });
  const message = (code: string) => errorText(code).message ?? code;

  async function check() {
    checking = true;
    failure = null;
    try {
      await invoke("konak_update_check");
    } finally {
      checking = false;
    }
  }

  async function install(version: string) {
    failure = null;
    notice = null;
    try {
      await invoke("konak_update_install", { version });
    } catch (e) {
      // Not a failure: the release was withdrawn, or another version replaced it (the card shows it).
      if (e === "konak_update_none" || e === "konak_update_changed") notice = message(String(e));
      else failure = message(String(e));
    }
  }

  let notice = $state<string | null>(null);
  let shownError = $derived(failure ?? (status?.error ? message(status.error) : null));
</script>

{#if status}
  <section aria-labelledby="konak-update-title" class="card gap-3">
    <div class="flex flex-wrap items-baseline justify-between gap-2">
      <h2 id="konak-update-title" class="text-base font-semibold">
        {status.offer ? t("panel.updates.konak.available", { version: status.offer.version }) : t("panel.updates.konak.title")}
      </h2>
      <span class="text-xs text-muted">{t("panel.updates.konak.current", { version: status.current })}</span>
    </div>

    {#if status.offer}
      <p class="text-[13px] text-muted">{t("panel.updates.konak.restart_note")}</p>
      {#if status.offer.notes}
        <details class="text-[13px]">
          <summary class="cursor-pointer text-link">{t("panel.updates.konak.notes")}</summary>
          <p class="mt-1 whitespace-pre-wrap">{status.offer.notes}</p>
        </details>
      {/if}
    {:else}
      <p class="text-[13px] text-muted">
        {status.checked_at ? t("panel.updates.konak.up_to_date") : ""}
        {status.checked_at ? t("panel.updates.konak.checked", { when: when(status.checked_at) }) : t("panel.updates.konak.not_checked")}
      </p>
    {/if}

    {#if shownError}<p class="text-xs text-error" role="alert">{shownError}</p>
    {:else if notice}<p class="text-xs text-muted" role="status">{notice}</p>{/if}

    <div class="flex flex-wrap gap-2">
      {#if status.offer}
        <button type="button" class="btn-primary" disabled={status.installing} onclick={() => status.offer && install(status.offer.version)}>
          {status.installing ? t("panel.updates.konak.installing") : t("panel.updates.konak.install")}
        </button>
      {/if}
      <button type="button" class="btn" disabled={checking || status.installing} onclick={check}>
        {checking ? t("panel.updates.konak.checking") : t("panel.updates.konak.check")}
      </button>
    </div>
    {#if status.installing}<p class="sr-only" role="status">{t("panel.updates.konak.installing")}</p>{/if}
  </section>
{/if}
