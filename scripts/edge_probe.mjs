// 用无头 Edge（在名单内）访问指定 URL，打印页面文本与进程名下命中的代理链路
// 用法: node edge_probe.mjs <url>
import { spawn, execSync } from "node:child_process";
import os from "node:os";
import path from "node:path";

const url = process.argv[2];
const EDGE = "C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe";
const PORT = 9334;
const profile = path.join(os.tmpdir(), `edge-probe-${Date.now()}`);
const child = spawn(EDGE, [
  "--headless=new", "--disable-gpu", "--no-first-run", "--disable-extensions",
  `--remote-debugging-port=${PORT}`, `--user-data-dir=${profile}`, "about:blank",
], { stdio: "ignore" });

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
async function getJson(path, tries = 30) {
  for (let i = 0; i < tries; i++) {
    try {
      const r = await fetch(`http://127.0.0.1:${PORT}${path}`);
      if (r.ok) return await r.json();
    } catch {}
    await sleep(400);
  }
  throw new Error("edge debug port not ready");
}
try {
  const list = await getJson("/json");
  const page = list.find((t) => t.type === "page");
  const ws = new WebSocket(page.webSocketDebuggerUrl);
  await new Promise((res, rej) => { ws.onopen = res; ws.onerror = rej; });
  let id = 0;
  const pending = new Map();
  ws.onmessage = (ev) => {
    const m = JSON.parse(ev.data);
    if (m.id && pending.has(m.id)) { pending.get(m.id)(m); pending.delete(m.id); }
  };
  const send = (method, params = {}) => new Promise((res) => {
    const mid = ++id; pending.set(mid, res);
    ws.send(JSON.stringify({ id: mid, method, params }));
  });
  await send("Page.enable");
  await send("Page.navigate", { url });
  await sleep(7000);
  const r = await send("Runtime.evaluate", { expression: "document.body ? document.body.innerText : ''", returnByValue: true });
  console.log((r.result?.result?.value || "").slice(0, 6000));
  ws.close();
} finally {
  try { execSync(`taskkill /PID ${child.pid} /T /F`, { stdio: "ignore" }); } catch {}
  await sleep(500);
  try { execSync(`rmdir /S /Q "${profile}"`, { stdio: "ignore", shell: "cmd.exe" }); } catch {}
}
process.exit(0);
