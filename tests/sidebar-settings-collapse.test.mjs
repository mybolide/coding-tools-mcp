import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";

const appShellPath = new URL("../src/lib/components/AppShell.svelte", import.meta.url);
const layoutPath = new URL("../src/routes/+layout.svelte", import.meta.url);

test("侧边栏设置分区默认收起并支持点击展开/折叠", async () => {
  const appShell = await readFile(appShellPath, "utf8");
  const layout = await readFile(layoutPath, "utf8");

  assert.match(layout, /let settingsOpen = \$state\(false\)/);
  assert.match(appShell, /settingsOpen = \$bindable\(false\)/);
  assert.match(appShell, /class="tx-settings-toggle"/);
  assert.match(appShell, /aria-expanded=\{settingsOpen\}/);
  assert.match(appShell, /\{#if settingsOpen\}[\s\S]*\{@render settingsNav\(\)\}/);
});

test("切换回工作区时自动收起设置分区，收起态保留当前设置项提示", async () => {
  const appShell = await readFile(appShellPath, "utf8");
  const layout = await readFile(layoutPath, "utf8");

  assert.match(layout, /function openWorkspace\(id: string\)[\s\S]*settingsOpen = false/);
  assert.match(appShell, /tx-settings-active-pill/);
});
