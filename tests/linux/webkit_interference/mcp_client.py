# Minimal MCP stdio client for one aad control session.
# argv: aad-binary script-json. Steps: [tool, args, save?] | ["sleep", ms] |
# ["http", url] | ["exec", argv, save?]; "$name.path" strings refer to saved
# results. One JSON line per step with CLOCK_MONOTONIC start/end, the clock the
# harness and its page-event server use.
import json, subprocess, sys, time, urllib.request
aad, script = sys.argv[1], json.loads(sys.argv[2])
p = subprocess.Popen([aad, 'mcp', '--allow-input'], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
mid = 0
def rpc(method, params=None, notify=False):
    global mid
    msg = {"jsonrpc": "2.0", "method": method}
    if params is not None: msg["params"] = params
    if not notify:
        mid += 1; msg["id"] = mid
    p.stdin.write(json.dumps(msg) + "\n"); p.stdin.flush()
    if notify: return None
    while True:
        r = json.loads(p.stdout.readline())
        if r.get("id") == mid: return r
rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t5", "version": "1"}})
rpc("notifications/initialized", notify=True)
env = {}
def sub(v):
    if isinstance(v, str) and v.startswith("$"):
        cur = env
        for k in v[1:].split("."): cur = cur[int(k)] if k.isdigit() else cur[k]
        return cur
    if isinstance(v, dict): return {k: sub(x) for k, x in v.items()}
    if isinstance(v, list): return [sub(x) for x in v]
    return v
failed = False
for step in script:
    kind, arg, save = step[0], step[1], (step[2] if len(step) > 2 else None)
    t0 = time.monotonic()
    if kind == "sleep":
        time.sleep(arg / 1000); continue
    if kind == "http":
        body = urllib.request.urlopen(arg, timeout=30).read().decode()
        shown = body
    elif kind == "exec":
        r = subprocess.run(sub(arg), capture_output=True, text=True, timeout=60)
        try: body = json.loads(r.stdout)
        except Exception: body = {"stdout": r.stdout[-2000:], "stderr": r.stderr[-2000:]}
        body = {"exit_code": r.returncode, "result": body}
        shown = json.loads(json.dumps(body))
        if isinstance(shown["result"], dict): shown["result"].pop("nodes", None)
    else:
        r = rpc("tools/call", {"name": kind, "arguments": sub(arg)})
        res = r.get("result", r)
        body = res.get("structuredContent")
        if body is None:
            try: body = json.loads(res["content"][0]["text"])
            except Exception: body = res
        body = {"isError": res.get("isError"), **body} if isinstance(body, dict) else body
        shown = json.loads(json.dumps(body))
        if isinstance(shown, dict) and isinstance(shown.get("data"), dict):
            shown["data"].pop("nodes", None); shown["data"].pop("view", None)
    if save: env[save] = body
    print(json.dumps({"step": kind, "start": t0, "end": time.monotonic(), "result": shown}, ensure_ascii=False), flush=True)
p.stdin.close(); p.wait(timeout=10)
