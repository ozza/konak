<script lang="ts">
  import { t } from "#lib/i18n.ts";
  import { applyTheme, loadTheme, THEMES, type Theme } from "#lib/theme.ts";

  // The theme lives in this browser profile (localStorage), so it can change even when Konak's settings
  // cannot be read.
  let theme = $state<Theme>(loadTheme());
  $effect(() => applyTheme(theme));
</script>

<fieldset class="flex flex-col gap-1.5">
  <legend class="mb-1.5 text-sm font-medium">{t("panel.header.theme")}</legend>
  <div class="flex flex-wrap gap-2">
    {#each THEMES as option (option)}
      <label class="flex min-h-10 cursor-pointer items-center gap-2 rounded-lg border border-control px-3 text-sm has-[:checked]:border-accent has-[:checked]:bg-accent/10">
        <input type="radio" name="theme" value={option} bind:group={theme} class="size-4 accent-accent" />
        {t(`panel.header.theme_${option}`)}
      </label>
    {/each}
  </div>
</fieldset>
