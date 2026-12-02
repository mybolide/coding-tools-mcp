#!/usr/bin/env python3
"""在 Mac 本机验证 neyna 工作区执行 kicad-cli 是否被放行。

凭据仅在本机读取（profiles.json），不向外传输。
用法: python3 verify_kicad.py [port]
"""
import base64
import hashlib
import json
import os
import re
import secrets
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

PORT = int(sys.argv[1]) if len(sys.argv) > 1 else 28769
BASE = f"http://127.0.0.1:{PORT}"
DATA = os.path.expanduser(
    "~/Library/Application Support/coding-tools-mcp-desktop/data/profiles.json"
)
KICAD = "/Applications/KiCad/KiCad.app/Contents/MacOS/kicad-cli"


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def post_form(url, fields):
    body = urllib.parse.urlencode(fields).encode()
    req = urllib.request.Request(url, data=body)
    opener = urllib.request.build_opener(NoRedirect)
    try:
        resp = opener.open(req, timeout=15)
        return resp.status, dict(resp.headers), resp.read().decode()
    except urllib.error.HTTPError as e:
        return e.code, dict(e.headers), e.read().decode()


def mcp_post(token, payload):
    req = urllib.request.Request(
        BASE + "/mcp",
        data=json.dumps(payload).encode(),
        headers={
            "Authorization": f"Bearer {token}",
            "Content-Type": "application/json",
            "Accept": "application/json, text/event-stream",
        },
    )
    try:
        resp = urllib.request.urlopen(req, timeout=30)
        raw = resp.read().decode()
        ctype = resp.headers.get("Content-Type", "")
    except urllib.error.HTTPError as e:
        print("MCP HTTP error:", e.code, e.read().decode()[:500])
        sys.exit(2)
    if "text/event-stream" in ctype:
        for line in raw.splitlines():
            if line.startswith("data:"):
                return json.loads(line[5:].strip())
        return {}
    return json.loads(raw) if raw.strip() else {}


def main():
    data = json.load(open(DATA))
    prof = next(p for p in data["profiles"] if p["name"] == "neyna")
    shared = data.get("shared_secrets", {})
    client_id = prof["auth"]["oauth_client_id"]
    password = shared.get("oauth_password", "")
    client_secret = shared.get("oauth_client_secret", "")
    if not password:
        print("no oauth_password in shared_secrets; keys:", list(shared))
        sys.exit(2)

    # PKCE
    verifier = secrets.token_urlsafe(48)
    challenge = (
        base64.urlsafe_b64encode(hashlib.sha256(verifier.encode()).digest())
        .decode()
        .rstrip("=")
    )
    redirect_uri = "http://127.0.0.1:9/callback"
    status, headers, _ = post_form(
        BASE + "/oauth/authorize",
        {
            "client_id": client_id,
            "redirect_uri": redirect_uri,
            "code_challenge": challenge,
            "code_challenge_method": "S256",
            "state": "verify",
            "password": password,
        },
    )
    loc = next((v for k, v in headers.items() if k.lower() == "location"), "")
    m = re.search(r"code=([0-9a-f]+)", loc)
    if status not in (302, 303, 307) or not m:
        print("authorize failed:", status, loc[:200])
        sys.exit(2)
    code = m.group(1)

    fields = {
        "grant_type": "authorization_code",
        "code": code,
        "redirect_uri": redirect_uri,
        "code_verifier": verifier,
        "client_id": client_id,
    }
    if client_secret:
        fields["client_secret"] = client_secret
    status, _, body = post_form(BASE + "/oauth/token", fields)
    if status != 200:
        print("token failed:", status, body[:300])
        sys.exit(2)
    token = json.loads(body)["access_token"]

    init = mcp_post(
        token,
        {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "verify-kicad", "version": "1.0"},
            },
        },
    )
    print("server:", json.dumps(init.get("result", {}).get("serverInfo", {})))

    out = mcp_post(
        token,
        {
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "exec_command",
                "arguments": {"cmd": f"{KICAD} version", "yield_time_ms": 8000},
            },
        },
    )
    result = out.get("result", {})
    # 兼容 MCP content 包装与裸 JSON 两种返回
    if "content" in result:
        for item in result["content"]:
            if item.get("type") == "text":
                try:
                    result = json.loads(item["text"])
                except (json.JSONDecodeError, KeyError):
                    pass
                break
    # 慢机器上可能仍在 running，轮询等待退出
    for _ in range(60):
        if result.get("termination_reason") != "running":
            break
        time.sleep(0.5)
        poll = mcp_post(
            token,
            {
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "write_stdin",
                    "arguments": {
                        "session_id": result.get("session_id"),
                        "chars": "",
                        "yield_time_ms": 500,
                    },
                },
            },
        )
        pr = poll.get("result", {})
        if "content" in pr:
            for item in pr["content"]:
                if item.get("type") == "text":
                    try:
                        pr = json.loads(item["text"])
                    except (json.JSONDecodeError, KeyError):
                        pass
                    break
        if pr:
            result = pr

    summary = {
        k: result.get(k)
        for k in (
            "ok",
            "command_ok",
            "exit_code",
            "status",
            "termination_reason",
            "stdout",
            "stderr",
            "error",
        )
    }
    print("RESULT:", json.dumps(summary, ensure_ascii=False, indent=2))
    if result.get("command_ok") is True:
        print("VERDICT: PASS — kicad-cli 真实执行成功")
    else:
        print("VERDICT: FAIL — 仍被拒绝或执行失败")


if __name__ == "__main__":
    main()