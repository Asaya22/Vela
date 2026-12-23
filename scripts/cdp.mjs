// Minimal CDP helper for the Vela WebView2.
// Usage:
//   node cdp.mjs eval "<js expression>"      -> prints JSON result
//   node cdp.mjs shot <out.png>              -> captures the webview page as png
import fs from "node:fs";

const list = await (await fetch("http://127.0.0.1:9222/json")).json();
const page = list.find((t) => t.type === "page");
if (!page) {
  console.error("no page target", JSON.stringify(list));
  process.exit(1);
}
const ws = new WebSocket(page.webSocketDebuggerUrl);
let id = 0;
const pending = new Map();
ws.onmessage = (ev) => {
  const msg = JSON.parse(ev.data);
  if (msg.id && pending.has(msg.id)) {
    pending.get(msg.id)(msg);
    pending.delete(msg.id);
  }
};
await new Promise((res, rej) => {
  ws.onopen = res;
  ws.onerror = rej;
});
function send(method, params = {}) {
  return new Promise((res) => {
    const mid = ++id;
    pending.set(mid, res);
    ws.send(JSON.stringify({ id: mid, method, params }));
  });
}
const [cmd, arg, arg2] = process.argv.slice(2);
if (cmd === "eval" || cmd === "evalfile") {
  const expression = cmd === "evalfile" ? fs.readFileSync(arg, "utf8") : arg;
  const r = await send("Runtime.evaluate", {
    expression,
    awaitPromise: true,
    returnByValue: true,
    userGesture: true,
  });
  if (r.result?.exceptionDetails) {
    console.error("EXCEPTION:", JSON.stringify(r.result.exceptionDetails.exception?.description || r.result.exceptionDetails));
    process.exit(2);
  }
  const v = r.result?.result?.value;
  console.log(typeof v === "string" ? v : JSON.stringify(v));
} else if (cmd === "shot") {
  const r = await send("Page.captureScreenshot", { format: "png" });
  fs.writeFileSync(arg, Buffer.from(r.result.data, "base64"));
  console.log("saved", arg);
} else {
  console.error("unknown cmd");
}
ws.close();
process.exit(0);
