// Run the embedded UI against simulated HTTP responses with Debian's node-jsdom.
const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { JSDOM } = require("jsdom");
const read = (file) => readFileSync("server/ui/" + file, "utf8");

async function test(local) {
  const { window } = new JSDOM(read("index.html"), { runScripts: "outside-only" });
  const doc = window.document;
  const calls = [];
  const sessions = ["one", "two"].map((id) => ({
    seen: "2s", addrStatus: "valid(1s)",
    ...(local ? { sessionId: id, peer: "192.0.2.1:42" } : {}),
  }));
  window.fetch = async (path, { method }) => {
    calls.push([method, path]);
    if (path === "/status") {
      return { ok: true, json: () => ({ nodes: 1, sessions: sessions.length, auth: local || undefined }) };
    }
    if (path === "/nodes/all") return { ok: true, json: () => ({ "node-id": sessions }) };
    if (path === "/sessions/two/check") return { ok: true, json: () => true };
    if (path === "/sessions/two") {
      sessions.pop();
      return { ok: true, status: 204 };
    }
    throw new Error("Unexpected UI request " + path);
  };
  window.eval(read("app.js"));
  await new Promise(setImmediate);
  const toggle = doc.querySelector(".node button");
  assert.ok(doc.querySelector("#nodes").textContent.includes("node-id"));
  assert.equal(doc.querySelector("#peer").hidden, !local);
  assert.equal(Boolean(toggle), local);
  if (local) {
    toggle.click();
    assert.equal(doc.querySelectorAll("section").length, 2);
    toggle.click();
    assert.equal(toggle.getAttribute("aria-expanded"), "false");
    toggle.click();
    const panel = doc.querySelectorAll("section")[1];
    await panel.querySelector(".check").onclick();
    assert.deepEqual(calls.at(-1), ["POST", "/sessions/two/check"]);
    assert.equal(panel.querySelector(".status").textContent, "Reachable");
    window.confirm = () => false;
    await panel.querySelector(".kick").onclick();
    assert.equal(calls.length, 3);
    window.confirm = () => true;
    await panel.querySelector(".kick").onclick();
    assert.deepEqual(calls[3], ["DELETE", "/sessions/two"]);
    assert.equal(doc.querySelector("#nodes tr").cells[2].textContent, "1");
  } else {
    assert.equal(doc.querySelector("#nodes section"), null);
    assert.equal(calls.length, 2);
  }
  window.close();
}

Promise.all([test(false), test(true)]).then(() => console.log("Public and local UI checks passed"));
