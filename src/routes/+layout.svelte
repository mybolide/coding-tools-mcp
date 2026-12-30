<script lang="ts">
  import "../app.css";
  import { onMount } from "svelte";
  import { listen } from "@tauri-apps/api/event";
  import { goto } from "$app/navigation";
  import { page } from "$app/stores";
  import { pickWorkspaceDirectory } from "$lib/pick-workspace-directory";
  import AppShell from "$lib/components/AppShell.svelte";
  import ToastHost from "$lib/components/ToastHost.svelte";
  import WorkspaceNavItem from "$lib/components/WorkspaceNavItem.svelte";
  import {
    createWorkspace,
    getActionsRuntimeStatus,
    getRuntimeStatus,
    listWorkspaces,
  } from "$lib/api/workspaces";
  import { getLastWorkspaceId } from "$lib/api/settings";
  import { actionsRuntimeStates, mcpRuntimeStates, workspaces } from "$lib/stores/app";
  import { showToast } from "$lib/stores/toast";
  import { startUiMemoryGuard } from "$lib/ui-memory-guard";
  import { startCloseGuard } from "$lib/close-guard";
  import CloseConfirmDialog from "$lib/components/CloseConfirmDialog.svelte";
  import type { RuntimeState } from "$lib/types";

  let { children } = $props();
  let closeConfirmOpen = $state(false);
  let settingsOpen = $state(false);

  const SETTINGS_ITEMS = [
    { path: "/settings/general", label: "通用" },
    { path: "/settings/keys", label: "共享密钥" },
    { path: "/settings/audit", label: "运行日志" },
    { path: "/settings/frp", label: "FRP 配置" },
    { path: "/settings/software", label: "软件管理" },
  ] as const;

  const activeSettingsLabel = $derived(
    SETTINGS_ITEMS.find((item) => $page.url.pathname === item.path)?.label ?? "",
  );

  async function refreshWorkspaces() {
    const items = await listWorkspaces();
    workspaces.set(items);

    const mcpStates: Record<string, RuntimeState> = {};
    const actionsStates: Record<string, RuntimeState> = {};
    await Promise.all(
      items.map(async (item) => {
        try {
          const [mcp, actions] = await Promise.all([
            getRuntimeStatus(item.id),
            getActionsRuntimeStatus(item.id),
          ]);
          mcpStates[item.id] = mcp.state;
          actionsStates[item.id] = actions.state;
        } catch {
          mcpStates[item.id] = "stopped";
          actionsStates[item.id] = "stopped";
        }
      }),
    );
    mcpRuntimeStates.set(mcpStates);
    actionsRuntimeStates.set(actionsStates);
  }

  async function addWorkspace() {
    try {
      const selected = await pickWorkspaceDirectory();
      if (!selected) return;
      const profile = await createWorkspace(selected);
      await refreshWorkspaces();
      settingsOpen = false;
      goto(`/workspace/${profile.id}`);
    } catch (error) {
      showToast(String(error), {
        title: "添加工作区失败",
        kind: "error",
        duration: 8000,
      });
    }
  }

  function openWorkspace(id: string) {
    settingsOpen = false;
    goto(`/workspace/${id}`);
  }

  function openSettingsPage(path: string) {
    settingsOpen = true;
    goto(path);
  }

  onMount(() => {
    const stopGuard = startUiMemoryGuard();
    const stopClose = startCloseGuard(() => {
      closeConfirmOpen = true;
    });
    let unlistenRestore: (() => void) | undefined;
    let disposed = false;
    void (async () => {
      try {
        unlistenRestore = await listen("runtimes-restored", () => {
          void refreshWorkspaces();
        });
        if (disposed) {
          unlistenRestore();
        }
      } catch {
        // Non-Tauri environment: ignore.
      }
    })();
    void (async () => {
      await refreshWorkspaces();
      const path = $page.url.pathname;
      if (path === "/") {
        const lastId = await getLastWorkspaceId();
        if (lastId && $workspaces.some((item) => item.id === lastId)) {
          goto(`/workspace/${lastId}`);
        } else if ($workspaces.length > 0) {
          goto(`/workspace/${$workspaces[0].id}`);
        }
      }
    })();
    return () => {
      disposed = true;
      unlistenRestore?.();
      stopGuard();
      stopClose();
    };
  });
</script>

<AppShell
  onAddWorkspace={addWorkspace}
  bind:settingsOpen
  settingsActiveLabel={activeSettingsLabel}
>
  {#snippet settingsNav()}
    {#each SETTINGS_ITEMS as item (item.path)}
      <button
        type="button"
        class="tx-settings-link {$page.url.pathname === item.path ? 'active' : ''}"
        onclick={() => openSettingsPage(item.path)}
      >
        {item.label}
      </button>
    {/each}
  {/snippet}
  {#snippet sidebar()}
    <div class="space-y-1">
      {#each $workspaces as workspace (workspace.id)}
        <WorkspaceNavItem
          workspace={workspace}
          active={$page.url.pathname === `/workspace/${workspace.id}`}
          mcpState={$mcpRuntimeStates[workspace.id] ?? "stopped"}
          actionsState={$actionsRuntimeStates[workspace.id] ?? "stopped"}
          onClick={() => openWorkspace(workspace.id)}
        />
      {/each}
    </div>
  {/snippet}

  {#snippet children()}
    {@render children()}
  {/snippet}
</AppShell>

<ToastHost />
<CloseConfirmDialog
  open={closeConfirmOpen}
  onCancel={() => {
    closeConfirmOpen = false;
  }}
/>
