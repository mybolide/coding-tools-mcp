<script lang="ts">
  import ThemeToggle from "$lib/components/ThemeToggle.svelte";
  import { APP_VERSION } from "$lib/app-version";
  import { REPO_URL } from "$lib/app-links";
  import { openUrl } from "$lib/api/app-info";
  import { message } from "@tauri-apps/plugin-dialog";
  import { ChevronDown, Github, Settings } from "@lucide/svelte";
  import type { Snippet } from "svelte";

  interface Props {
    children: Snippet;
    sidebar: Snippet;
    onAddWorkspace?: () => void | Promise<void>;
    settingsNav?: Snippet;
    settingsOpen?: boolean;
    settingsActiveLabel?: string;
  }

  let {
    children,
    sidebar,
    onAddWorkspace,
    settingsNav,
    settingsOpen = $bindable(false),
    settingsActiveLabel = "",
  }: Props = $props();

  async function openRepo() {
    try {
      await openUrl(REPO_URL);
    } catch (e) {
      await message(String(e), { title: "无法打开仓库", kind: "error" });
    }
  }
</script>

<div class="app-layout">
  <aside class="tx-sidebar">
    <div class="tx-sidebar-header">
      <div class="flex items-start justify-between gap-2">
        <div>
          <p class="tx-brand-kicker">Coding Tools</p>
          <h1 class="tx-brand-title">桌面控制台</h1>
        </div>
        <ThemeToggle />
      </div>
      {#if onAddWorkspace}
        <button type="button" class="tx-btn-primary tx-btn-sidebar" onclick={onAddWorkspace}>
          添加工作区
        </button>
      {/if}
    </div>

    <div class="tx-sidebar-body">
      {#if onAddWorkspace}
        <p class="tx-sidebar-section-label">工作区</p>
      {/if}
      {@render sidebar()}
    </div>

    {#if settingsNav}
      <div class="tx-sidebar-footer">
        <button
          type="button"
          class="tx-settings-toggle"
          class:has-active={Boolean(settingsActiveLabel) && !settingsOpen}
          aria-expanded={settingsOpen}
          aria-controls="tx-sidebar-settings-nav"
          onclick={() => (settingsOpen = !settingsOpen)}
        >
          <span class="tx-settings-toggle__main">
            <Settings size={14} strokeWidth={2} aria-hidden="true" />
            <span>设置</span>
            {#if !settingsOpen && settingsActiveLabel}
              <span class="tx-settings-active-pill">{settingsActiveLabel}</span>
            {/if}
          </span>
          <ChevronDown
            size={14}
            strokeWidth={2}
            class={`tx-settings-chevron ${settingsOpen ? "open" : ""}`}
            aria-hidden="true"
          />
        </button>
        {#if settingsOpen}
          <nav id="tx-sidebar-settings-nav" class="tx-settings-nav" aria-label="全局设置">
            {@render settingsNav()}
          </nav>
        {/if}
        <div class="tx-app-meta">
          <p class="tx-app-version">v{APP_VERSION}</p>
          <button type="button" class="tx-repo-link" onclick={() => void openRepo()}>
            <Github size={12} strokeWidth={2} />
            <span>仓库</span>
          </button>
        </div>
      </div>
    {:else}
      <div class="tx-sidebar-footer">
        <div class="tx-app-meta">
          <p class="tx-app-version">v{APP_VERSION}</p>
          <button type="button" class="tx-repo-link" onclick={() => void openRepo()}>
            <Github size={12} strokeWidth={2} />
            <span>仓库</span>
          </button>
        </div>
      </div>
    {/if}
  </aside>

  <main class="tx-main">
    {@render children()}
  </main>
</div>

<svelte:head>
  <title>Coding Tools MCP</title>
</svelte:head>
