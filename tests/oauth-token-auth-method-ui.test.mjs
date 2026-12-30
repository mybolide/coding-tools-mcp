import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";

const authFormPath = new URL("../src/lib/components/AuthConfigForm.svelte", import.meta.url);
const quickCopyPath = new URL("../src/lib/components/GptQuickCopy.svelte", import.meta.url);
const typesPath = new URL("../src/lib/types.ts", import.meta.url);

test("MCP OAuth 认证表单提供三档令牌验证方式并默认使用自动兼容模式", async () => {
  const [authForm, types] = await Promise.all([
    readFile(authFormPath, "utf8"),
    readFile(typesPath, "utf8"),
  ]);

  assert.match(types, /OAuthTokenAuthMethod = "auto" \| "client_secret" \| "none"/);
  assert.match(types, /oauth_token_auth_method\?: OAuthTokenAuthMethod/);
  assert.match(authForm, /value: "auto"/);
  assert.match(authForm, /value: "client_secret"/);
  assert.match(authForm, /value: "none"/);
  assert.match(authForm, /令牌验证方式/);
  assert.match(authForm, /bind:value=\{draft\.oauth_token_auth_method\}/);
});

test("GPT 配置卡片根据当前令牌验证方式提示 Client Secret 用途", async () => {
  const quickCopy = await readFile(quickCopyPath, "utf8");

  assert.match(quickCopy, /mcpSecretHint/);
  assert.match(quickCopy, /ChatGPT 连接器必填/);
});
