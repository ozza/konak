<script lang="ts">
  import { invoke } from "@tauri-apps/api/core";
  import { tick } from "svelte";
  import { t } from "#lib/i18n.ts";
  import { errorText, oneAtATime } from "./api";

  const LINES = 8;
  const REFRESH_MS = 5000;
  // `version` changes after an operation on the app, so the preview reloads at once.
  let { id, version, onopen }: { id: string; version: number; onopen: () => void } = $props();

  let text = $state<string | null>(null);
  let error = $state<string | null>(null);
  let pre = $state<HTMLPreElement>();

  // The parent passes `app.id` from a list that is rebuilt on every poll; a derived value changes only
  // when the id or the version really does.
  const currentId = $derived(id);
  const currentVersion = $derived(version);

  // While text is selected in the preview (to copy it), a refresh would drop the selection: skip it.
  const selecting = () => {
    const sel = window.getSelection();
    return !!pre && !!sel && !sel.isCollapsed && pre.contains(sel.anchorNode);
  };

  // A refresh keeps what is shown until the new text arrives, changes nothing when the text is the same,
  // and keeps the horizontal scroll, so the lines being read do not jump.
  async function load(current: string, quiet: boolean) {
    try {
      // Already redacted by the backend (apps::logs).
      const s = (await invoke<string>("app_logs", { id: current, lines: LINES })).trim();
      if (current !== currentId || s === text) return;
      const left = pre?.scrollLeft ?? 0;
      text = s;
      error = null;
      await tick();
      if (pre) pre.scrollLeft = left;
    } catch (e) {
      if (current !== currentId || quiet) return;
      const f = errorText(e);
      error = f.message ?? f.details;
    }
  }

  $effect(() => {
    const current = currentId;
    void currentVersion;
    text = null;
    error = null;
    // The first load goes through the polls' guard too: while it has not answered, no poll starts.
    const guarded = oneAtATime((quiet: boolean) => load(current, quiet));
    guarded(false);
    const timer = setInterval(() => document.visibilityState === "visible" && !selecting() && guarded(true), REFRESH_MS);
    return () => clearInterval(timer);
  });
</script>

<div class="card">
  <div class="flex items-center justify-between gap-3">
    <h2 class="label-caps">{t("panel.detail.recent_logs")}</h2>
    <button type="button" class="btn min-h-8 px-2.5 text-xs" onclick={onopen}>{t("panel.detail.full_logs")}</button>
  </div>
  {#if error}
    <p class="text-sm text-error" role="alert">{error}</p>
  {:else}
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
    <pre
      bind:this={pre}
      tabindex="0"
      class="min-h-24 overflow-x-auto rounded-lg border border-border-soft bg-console px-3.5 py-3 font-mono text-xs leading-relaxed text-console-text focus-visible:outline-2 focus-visible:outline-link">{text ===
      null
        ? t("panel.logs.loading")
        : text || t("panel.logs.empty")}</pre>
  {/if}
  <p class="text-xs text-muted">{t("panel.detail.logs_note")}</p>
</div>
