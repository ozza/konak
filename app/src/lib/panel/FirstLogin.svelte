<script lang="ts">
  import { invoke } from "@tauri-apps/api/core";
  import { t } from "#lib/i18n.ts";
  import { errorText, onRequest } from "./api";

  // The first account of an unclaimed app: its user, and its generated password, fetched from the
  // backend only when Show is pressed. It lives in this component instance only: Hide forgets it, and
  // closing the page drops it. Copy never brings it here: Konak puts it on the clipboard itself.
  let { id, user }: { id: string; user: string } = $props();
  const secret = onRequest(() => invoke<string>("first_login_password", { id }));

  let shown = $state<string | null>(null);
  let pending = $state(false);
  let note = $state("");
  let error = $state<string | null>(null);

  async function attempt(f: () => Promise<void>) {
    pending = true;
    error = null;
    note = "";
    try {
      await f();
    } catch (e) {
      const text = errorText(e);
      error = text.message ?? text.details;
    } finally {
      pending = false;
    }
  }

  function toggle() {
    if (shown) {
      shown = null;
      secret.forget();
    } else {
      attempt(async () => {
        try {
          shown = await secret.get();
        } catch (e) {
          secret.forget();
          throw e;
        }
      });
    }
  }

  const copy = () =>
    attempt(async () => {
      await invoke("copy_first_login_password", { id });
      note = t("panel.first_login.copied");
    });
</script>

<div class="flex flex-col gap-2">
  <dl class="grid grid-cols-[max-content_minmax(0,1fr)] items-center gap-x-4 gap-y-2 text-[13px] text-warn-text">
    <dt>{t("panel.first_login.user")}</dt>
    <dd class="font-mono break-all text-text select-all">{user}</dd>
    <dt>{t("panel.first_login.password")}</dt>
    <dd class="flex min-w-0 flex-wrap items-center gap-2">
      {#if shown}
        <span class="min-w-0 font-mono break-all text-text select-all">{shown}</span>
      {:else}
        <span class="font-mono text-text" aria-hidden="true">••••••••••••</span>
        <span class="sr-only">{t("panel.first_login.hidden")}</span>
      {/if}
      <button type="button" class="btn" disabled={pending} onclick={toggle}>{shown ? t("panel.first_login.hide") : t("panel.first_login.show")}</button>
      <button type="button" class="btn" disabled={pending} onclick={copy}>{t("panel.first_login.copy")}</button>
    </dd>
  </dl>
  <p class="text-[13px] text-warn-text" role="status" aria-live="polite">{note}</p>
  {#if error}
    <p class="rounded-md border border-error-border bg-error-bg p-2 text-[13px]" role="alert">{error}</p>
  {/if}
</div>
