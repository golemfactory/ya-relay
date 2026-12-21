const byId = (id) => document.getElementById(id);
const table = byId("nodes");
const more = byId("more");
const refresh = byId("refresh");
const error = byId("error");
let nodes;

async function request(path, method = "GET") {
  const response = await fetch(path, { method, cache: "no-store" });
  if (!response.ok) throw new Error(`Request failed (HTTP ${response.status})`);
  if (response.status !== 204) return response.json();
}

// A full page may be truncated. Walk each smaller prefix instead.
async function* fetchNodes(prefix = "") {
  const entries = Object.entries(await request(`/nodes/${prefix || "all"}`));
  if (entries.length < 50 || prefix.length === 8) {
    yield* entries.sort(([a], [b]) => a.localeCompare(b));
  } else {
    for (const digit of "0123456789abcdef") yield* fetchNodes(prefix + digit);
  }
}

function sessionDetails(session) {
  const panel = byId("session").content.firstElementChild.cloneNode(true);
  const check = panel.querySelector(".check");
  const kick = panel.querySelector(".kick");
  const status = panel.querySelector(".status");
  const path = "/sessions/" + encodeURIComponent(session.sessionId);
  panel.querySelector(".address").textContent = session.peer;
  panel.querySelector("code").textContent = session.sessionId;
  status.textContent = `Last response ${session.seen} ago · ${session.addrStatus}`;

  async function run(action) {
    check.disabled = kick.disabled = true;
    try {
      await action();
    } catch (e) {
      status.textContent = e.message;
    } finally {
      check.disabled = kick.disabled = false;
    }
  }

  check.onclick = () => run(async () => {
    status.textContent = "Checking…";
    const reachable = await request(path + "/check", "POST");
    status.textContent = reachable ? "Reachable" : "Unreachable";
  });
  kick.onclick = () => {
    if (!window.confirm(`Disconnect session ${session.sessionId}?`)) return;
    return run(async () => {
      await request(path, "DELETE");
      await load(true);
    });
  };
  return panel;
}

function ageSeconds({ seen }) {
  const units = { s: 1, ms: 1e-3, "µs": 1e-6, ns: 1e-9 };
  return parseFloat(seen) * units[seen.replace(/[\d.]/g, "")];
}

function addNode(nodeId, sessions, local) {
  const row = table.insertRow();
  const id = row.insertCell();
  id.className = "node";
  const age = Math.min(...sessions.map(ageSeconds));
  row.insertCell().textContent = Number.isFinite(age) ? `${Math.round(age)} s ago` : "—";
  row.insertCell().textContent = sessions.length;
  if (local) row.insertCell().textContent = sessions[0]?.peer ?? "—";
  const reachable = sessions.some((s) => s.addrStatus.startsWith("valid("));
  row.insertCell().textContent = reachable ? "Yes" : "—";

  const visible = local ? sessions.filter((s) => s.sessionId) : [];
  if (!visible.length) {
    id.textContent = nodeId;
    return;
  }
  const toggle = document.createElement("button");
  const details = table.insertRow();
  details.hidden = true;
  const cell = details.insertCell();
  cell.colSpan = row.cells.length;
  toggle.textContent = nodeId + " ▸";
  toggle.setAttribute("aria-expanded", "false");
  toggle.onclick = () => {
    if (!cell.hasChildNodes()) cell.append(...visible.map(sessionDetails));
    details.hidden = !details.hidden;
    toggle.textContent = nodeId + (details.hidden ? " ▸" : " ▾");
    toggle.setAttribute("aria-expanded", String(!details.hidden));
  };
  id.append(toggle);
}

async function load(reset) {
  refresh.disabled = more.disabled = true;
  error.hidden = true;
  try {
    if (reset) {
      table.replaceChildren();
      more.hidden = true;
      byId("peer").hidden = true;
      const status = await request("/status");
      byId("access").textContent = status.auth ? "Local administration" : "Public view";
      byId("peer").hidden = !status.auth;
      byId("counts").textContent = `${status.nodes} nodes · ${status.sessions} active sessions`;
      nodes = fetchNodes();
    }
    for (let i = 0; i < 10; i++) {
      const { done, value } = await nodes.next();
      more.hidden = done;
      if (done) break;
      addNode(value[0], value[1].filter(Boolean), !byId("peer").hidden);
    }
  } catch (e) {
    error.textContent = e.message;
    error.hidden = false;
    more.hidden = true;
  } finally {
    refresh.disabled = more.disabled = false;
  }
}

refresh.onclick = () => load(true);
more.onclick = () => load(false);
load(true);
