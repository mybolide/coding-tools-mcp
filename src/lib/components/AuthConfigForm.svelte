<script lang="ts">
  import { message } from "@tauri-apps/plugin-dialog";
  import SecretInput from "$lib/components/SecretInput.svelte";
  import {
    getWorkspaceSecret,
    regenerateWorkspaceSecret,
    getSharedSecret,
    setSharedSecret,
    regenerateSharedSecret,
    type WorkspaceSecretKey,
    type SharedSecretKey,
  } from "$lib/api/secrets";
  import type { AuthConfig, OAuthTokenAuthMethod } from "$lib/types";

  export interface SaveAuthOptions {
    skipRuntimeRestart?: boolean;
  }

  interface Props {
    workspaceId: string;
    auth: AuthConfig;
    onSaveProfile: (auth: AuthConfig, options?: SaveAuthOptions) => void | Promise<void>;
  }

  const AUTH_OPTIONS = [
    { value: "oauth", label: "OAuth" },
    { value: "bearer", label: "Bearer Token" },
    { value: "noauth", label: "不启用认证" },
  ] as const;

  const OAUTH_TOKEN_AUTH_OPTIONS: readonly {
    value: OAuthTokenAuthMethod;
    label: string;
    hint: string;
  }[] = [
    {
      value: "auto",
      label: "自动兼容（推荐：同时支持 Client Secret 与 PKCE）",
      hint: "默认同时声明 client_secret_basic、client_secret_post 与 none；客户端携带密钥时严格校验，纯 PKCE 客户端也可直连。",
    },
    {
      value: "client_secret",
      label: "强制客户端密钥（client_secret_basic / post）",
      hint: "仅允许携带有效 OAuth Client Secret 的客户端换取令牌。",
    },
    {
      value: "none",
      label: "仅 PKCE（none，不校验客户端密钥）",
      hint: "仅校验授权口令与 PKCE S256，不向客户端声明或要求 Client Secret。",
    },
  ];

  function normalizeTokenAuthMethod(value?: string): OAuthTokenAuthMethod {
    return value === "client_secret" || value === "none" ? value : "auto";
  }

  let { workspaceId, auth, onSaveProfile }: Props = $props();

  let draft = $state<AuthConfig>({
    type: "oauth",
    oauth_client_id: "",
    use_shared_secrets: false,
    oauth_token_auth_method: "auto",
  });
  let saving = $state(false);
  let secrets = $state<Partial<Record<WorkspaceSecretKey, string>>>({});
  let loadedSecrets = $state<Partial<Record<WorkspaceSecretKey, string>>>({});
  let loadedSharedOauthClientId = $state("");
  let regenerating = $state<WorkspaceSecretKey | null>(null);
  let secretsLoadSeq = 0;
  let suppressSecretsReload = $state(false);

  const secretsDirty = $derived(
    (Object.keys(secrets) as WorkspaceSecretKey[]).some(
      (k) => secrets[k] !== loadedSecrets[k],
    ),
  );

  const dirty = $derived(
    draft.type !== auth.type ||
      (draft.use_shared_secrets
        ? draft.oauth_client_id !== loadedSharedOauthClientId
        : draft.oauth_client_id !== auth.oauth_client_id) ||
      draft.use_shared_secrets !== !!auth.use_shared_secrets ||
      normalizeTokenAuthMethod(draft.oauth_token_auth_method) !==
        normalizeTokenAuthMethod(auth.oauth_token_auth_method) ||
      secretsDirty,
  );

  const showOAuth = $derived(draft.type === "oauth");
  const showBearer = $derived(draft.type === "bearer");
  const currentTokenAuthHint = $derived(
    OAUTH_TOKEN_AUTH_OPTIONS.find(
      (item) => item.value === normalizeTokenAuthMethod(draft.oauth_token_auth_method),
    )?.hint ?? "",
  );

  $effect(() => {
    draft = {
      type: auth.type,
      oauth_client_id: auth.oauth_client_id,
      use_shared_secrets: !!auth.use_shared_secrets,
      oauth_token_auth_method: normalizeTokenAuthMethod(auth.oauth_token_auth_method),
    };
  });

  $effect(() => {
    if (suppressSecretsReload) return;
    const id = workspaceId;
    const authType = draft.type;
    const useShared = draft.use_shared_secrets ?? false;
    void loadSecrets(id, authType, useShared);
  });

  async function loadSecrets(id: string, authType: string, useShared: boolean) {
    const seq = ++secretsLoadSeq;
    const sharedClientId =
      authType === "oauth" && useShared ? await getSharedSecret("oauth_client_id") : null;
    const keys: WorkspaceSecretKey[] = [];
    if (authType === "oauth") {
      keys.push("oauth_client_secret", "oauth_password");
    } else if (authType === "bearer") {
      keys.push("bearer_token");
    }
    if (keys.length === 0) {
      if (seq !== secretsLoadSeq) return;
      secrets = {};
      loadedSecrets = {};
      return;
    }
    const loaded = await Promise.all(
      keys.map(async (key) => {
        const value = useShared
          ? await getSharedSecret(key as SharedSecretKey)
          : await getWorkspaceSecret(id, key);
        return [key, value ?? ""] as const;
      }),
    );
    if (seq !== secretsLoadSeq) return;
    if (authType === "oauth" && useShared) {
      draft = { ...draft, oauth_client_id: sharedClientId ?? "" };
      loadedSharedOauthClientId = sharedClientId ?? "";
    } else {
      loadedSharedOauthClientId = "";
    }
    secrets = Object.fromEntries(loaded);
    loadedSecrets = Object.fromEntries(loaded);
  }

  async function save() {
    if (saving || !dirty) return;
    saving = true;
    suppressSecretsReload = true;
    try {
      let sharedSecretChanged = false;
      const clientId =
        draft.type === "oauth" && draft.use_shared_secrets
          ? draft.oauth_client_id.trim()
          : "";
      if (draft.type === "oauth" && draft.use_shared_secrets) {
        if (!clientId) throw new Error("OAuth Client ID 不能为空");
        sharedSecretChanged = clientId !== loadedSharedOauthClientId;
      }
      // Persist profile first so secret-triggered restart sees updated flags.
      await onSaveProfile({ ...draft }, { skipRuntimeRestart: sharedSecretChanged });
      if (sharedSecretChanged) {
        await setSharedSecret("oauth_client_id", clientId);
        loadedSharedOauthClientId = clientId;
      }
      // Auth save only persists profile fields; secrets are already stored by regenerate.
      loadedSecrets = { ...secrets };
    } catch (error) {
      await message(String(error), { title: "保存失败", kind: "error" });
    } finally {
      suppressSecretsReload = false;
      saving = false;
    }
  }

  async function regenerate(key: WorkspaceSecretKey) {
    if (regenerating) return;
    regenerating = key;
    try {
      const value = draft.use_shared_secrets
        ? await regenerateSharedSecret(key as SharedSecretKey)
        : await regenerateWorkspaceSecret(workspaceId, key);
      secrets = { ...secrets, [key]: value };
    } catch (error) {
      await message(String(error), { title: "重新生成失败", kind: "error" });
    } finally {
      regenerating = null;
    }
  }
</script>

<form
  class="grid gap-3"
  onsubmit={(event) => {
    event.preventDefault();
    void save();
  }}
>
  <p class="text-xs text-[var(--color-text-muted)]">
    复制 Client ID / 密钥等请用上方「GPT 配置」卡片；此处可修改认证类型与重新生成密钥。
  </p>

  <label class="grid gap-1">
    <span class="text-xs text-[var(--color-text-muted)]">认证类型</span>
    <select
      class="rounded-md border border-[var(--color-border)] bg-[var(--color-bg)] px-2.5 py-1.5 text-sm"
      bind:value={draft.type}
    >
      {#each AUTH_OPTIONS as option}
        <option value={option.value}>{option.label}</option>
      {/each}
    </select>
  </label>

  <label class="flex items-center gap-2">
    <input
      type="checkbox"
      class="h-4 w-4"
      bind:checked={draft.use_shared_secrets}
    />
    <span class="text-xs text-[var(--color-text-muted)]">使用全局共享密钥（在「设置 → 共享密钥」中管理）</span>
  </label>

  {#if showOAuth}
    <label class="grid gap-1">
      <span class="text-xs text-[var(--color-text-muted)]">令牌验证方式</span>
      <select
        class="rounded-md border border-[var(--color-border)] bg-[var(--color-bg)] px-2.5 py-1.5 text-sm"
        bind:value={draft.oauth_token_auth_method}
      >
        {#each OAUTH_TOKEN_AUTH_OPTIONS as option}
          <option value={option.value}>{option.label}</option>
        {/each}
      </select>
      {#if currentTokenAuthHint}
        <span class="text-[11px] leading-4 text-[var(--color-text-muted)]">
          {currentTokenAuthHint}
        </span>
      {/if}
    </label>

    <label class="grid gap-1">
      <span class="text-xs text-[var(--color-text-muted)]">OAuth 客户端 ID</span>
      <input
        type="text"
        class="rounded-md border border-[var(--color-border)] bg-[var(--color-bg)] px-2.5 py-1.5 font-mono text-sm"
        bind:value={draft.oauth_client_id}
        readonly={draft.use_shared_secrets}
      />
    </label>

    <div class="grid gap-1">
      <span class="text-xs text-[var(--color-text-muted)]">OAuth 客户端密钥</span>
      <SecretInput
        value={secrets.oauth_client_secret ?? ""}
        placeholder="加载中…"
        readonly
        onRegenerate={() => void regenerate("oauth_client_secret")}
        regenerating={regenerating === "oauth_client_secret"}
      />
    </div>

    <div class="grid gap-1">
      <span class="text-xs text-[var(--color-text-muted)]">授权口令</span>
      <SecretInput
        value={secrets.oauth_password ?? ""}
        placeholder="ChatGPT 首次授权时输入这个口令"
        readonly
        onRegenerate={() => void regenerate("oauth_password")}
        regenerating={regenerating === "oauth_password"}
      />
    </div>
  {/if}

  {#if showBearer}
    <div class="grid gap-1">
      <span class="text-xs text-[var(--color-text-muted)]">Bearer Token</span>
      <SecretInput
        value={secrets.bearer_token ?? ""}
        placeholder="加载中…"
        readonly
        onRegenerate={() => void regenerate("bearer_token")}
        regenerating={regenerating === "bearer_token"}
      />
    </div>
  {/if}

  <div class="flex justify-end pt-1">
    <button
      type="submit"
      class="rounded-md bg-[var(--color-accent)] px-3 py-1.5 text-sm font-medium text-white transition-opacity hover:opacity-90 disabled:opacity-50"
      disabled={saving || !dirty}
    >
      {saving ? "保存中…" : "保存配置"}
    </button>
  </div>
</form>
