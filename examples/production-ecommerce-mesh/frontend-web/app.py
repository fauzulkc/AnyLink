#!/usr/bin/env python3
"""Shop Platform Frontend Web Dashboard: interactive live mesh console."""

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
import signal
import sys
from urllib.parse import urlparse
from urllib.request import Request, urlopen

API_GATEWAY_URL = os.environ.get("API_GATEWAY_URL", "http://api-gateway:8080").rstrip("/")
ANALYTICS_URL = os.environ.get("ANALYTICS_URL", "http://analytics-service:8081").rstrip("/")
LISTEN_PORT = int(os.environ.get("LISTEN_PORT", "8082"))

DASHBOARD_HTML = """<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1" />
<title>AnyLink Shop Platform · Live 6-Service Mesh</title>
<style>
  :root {
    --bg: #0b0f17;
    --panel: #111827;
    --panel-2: #172033;
    --border: #243047;
    --text: #e5edf8;
    --muted: #8ea0bd;
    --accent: #38bdf8;
    --ok: #22c55e;
    --warn: #f59e0b;
    --bad: #ef4444;
    --mono: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  }
  * { box-sizing: border-box; }
  body {
    margin: 0;
    font-family: Inter, -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
    background: radial-gradient(circle at top right, #11243f 0%, var(--bg) 52%);
    color: var(--text);
    min-height: 100vh;
  }
  .wrap { max-width: 1180px; margin: 0 auto; padding: 28px 20px 48px; }
  header {
    display: flex; justify-content: space-between; align-items: center; gap: 16px;
    border-bottom: 1px solid var(--border); padding-bottom: 18px; margin-bottom: 24px;
  }
  h1 { margin: 0; font-size: 22px; letter-spacing: -0.02em; }
  .sub { color: var(--muted); font-size: 13px; margin-top: 4px; }
  .pill {
    display: inline-flex; align-items: center; gap: 8px; padding: 6px 12px;
    border-radius: 999px; font-size: 12px; font-weight: 600;
    background: rgba(34,197,94,0.14); color: #86efac; border: 1px solid rgba(34,197,94,0.35);
  }
  .pill.bad { background: rgba(239,68,68,0.14); color: #fca5a5; border-color: rgba(239,68,68,0.35); }
  .dot { width: 8px; height: 8px; border-radius: 50%; background: currentColor; }
  .kpis { display: grid; grid-template-columns: repeat(auto-fit, minmax(180px, 1fr)); gap: 14px; margin-bottom: 22px; }
  .card {
    background: linear-gradient(180deg, var(--panel-2), var(--panel));
    border: 1px solid var(--border); border-radius: 12px; padding: 16px;
  }
  .kpi-label { color: var(--muted); font-size: 12px; text-transform: uppercase; letter-spacing: 0.05em; }
  .kpi-val { font-size: 26px; font-weight: 700; margin-top: 6px; font-family: var(--mono); }
  .grid { display: grid; grid-template-columns: 1.35fr 0.65fr; gap: 16px; margin-bottom: 20px; }
  @media (max-width: 900px) { .grid { grid-template-columns: 1fr; } }
  h2 { margin: 0 0 12px; font-size: 15px; font-weight: 600; color: #dbeafe; }
  table { width: 100%; border-collapse: collapse; font-size: 13px; }
  th, td { text-align: left; padding: 9px 8px; border-bottom: 1px solid var(--border); }
  th { color: var(--muted); font-weight: 600; font-size: 11px; text-transform: uppercase; }
  td.mono { font-family: var(--mono); }
  .badge {
    display: inline-block; padding: 2px 8px; border-radius: 6px; font-size: 11px; font-weight: 600;
  }
  .badge.ok { background: rgba(34,197,94,0.16); color: #86efac; }
  .badge.warn { background: rgba(245,158,11,0.16); color: #fcd34d; }
  .svc-grid { display: grid; grid-template-columns: repeat(auto-fit, minmax(170px, 1fr)); gap: 10px; }
  .svc {
    padding: 10px 12px; border-radius: 9px; border: 1px solid var(--border);
    background: rgba(15,23,42,0.75); font-size: 12px;
  }
  .svc-name { font-weight: 600; font-family: var(--mono); }
  .svc-state { color: #86efac; margin-top: 3px; }
  form { display: grid; gap: 10px; }
  label { font-size: 12px; color: var(--muted); display: grid; gap: 4px; }
  input {
    background: #0b1220; border: 1px solid var(--border); color: var(--text);
    border-radius: 8px; padding: 8px 10px; font-size: 13px;
  }
  button {
    margin-top: 4px; background: var(--accent); color: #052236; font-weight: 700;
    border: none; border-radius: 8px; padding: 10px 12px; cursor: pointer;
  }
  button:hover { filter: brightness(1.08); }
  pre {
    background: #080d16; border: 1px solid var(--border); border-radius: 8px;
    padding: 12px; overflow: auto; font-size: 11.5px; color: #bae6fd; max-height: 220px;
    font-family: var(--mono); margin: 0;
  }
</style>
</head>
<body>
<div class="wrap">
  <header>
    <div>
      <h1>AnyLink Shop Platform · Production Mesh</h1>
      <div class="sub">Postgres 16 + Redis 7 + API Gateway + Order Worker + Analytics + Web Dashboard on ext4 named volumes</div>
    </div>
    <div id="mesh-pill" class="pill"><span class="dot"></span><span>Connecting...</span></div>
  </header>

  <div class="kpis">
    <div class="card"><div class="kpi-label">Total Orders</div><div id="k-orders" class="kpi-val">-</div></div>
    <div class="card"><div class="kpi-label">Fulfilled</div><div id="k-fulfilled" class="kpi-val">-</div></div>
    <div class="card"><div class="kpi-label">Total Revenue</div><div id="k-revenue" class="kpi-val">-</div></div>
    <div class="card"><div class="kpi-label">Avg Latency</div><div id="k-latency" class="kpi-val">-</div></div>
    <div class="card"><div class="kpi-label">Redis Queue</div><div id="k-queue" class="kpi-val">-</div></div>
    <div class="card"><div class="kpi-label">ext4 Receipts</div><div id="k-receipts" class="kpi-val">-</div></div>
  </div>

  <div class="card" style="margin-bottom:20px;">
    <h2>6-Service Mesh Topology Health</h2>
    <div id="svc-grid" class="svc-grid"></div>
  </div>

  <div class="grid">
    <div class="card">
      <h2>Live Orders (PostgreSQL 16)</h2>
      <table>
        <thead><tr><th>ID</th><th>Customer</th><th>Item</th><th>Qty</th><th>Total</th><th>Status</th><th>Latency</th></tr></thead>
        <tbody id="orders-body"><tr><td colspan="7" style="color:var(--muted)">Loading...</td></tr></tbody>
      </table>
    </div>
    <div class="card">
      <h2>Submit Real Order</h2>
      <form id="order-form">
        <label>Customer <input name="customer" value="Ada Lovelace" required /></label>
        <label>Item <input name="item" value="NVMe Dev Kit" required /></label>
        <label>Quantity <input name="quantity" type="number" min="1" value="2" required /></label>
        <label>Unit Price ($) <input name="unit_price" type="number" step="0.01" min="0" value="149.50" required /></label>
        <button type="submit">Dispatch Order to Redis Queue</button>
      </form>
      <div id="form-msg" style="font-size:12px;color:var(--muted);margin-top:8px;"></div>
    </div>
  </div>

  <div class="card">
    <h2>Atomic Contract Bus Receipts (/shared/contracts/receipts)</h2>
    <pre id="receipts-json">[]</pre>
  </div>
</div>
<script>
async function refresh() {
  try {
    const res = await fetch('/api/snapshot');
    const data = await res.json();
    const s = data.stats || {};
    const gw = data.gateway_health || {};
    const ok = gw.status === 'ok';
    const pill = document.getElementById('mesh-pill');
    pill.className = ok ? 'pill' : 'pill bad';
    pill.querySelector('span:last-child').textContent = ok ? '6/6 Mesh Services Healthy' : 'Mesh Degraded';

    document.getElementById('k-orders').textContent = s.total_orders ?? 0;
    document.getElementById('k-fulfilled').textContent = s.fulfilled_orders ?? 0;
    document.getElementById('k-revenue').textContent = '$' + Number(s.total_revenue ?? 0).toFixed(2);
    document.getElementById('k-latency').textContent = Number(s.avg_processing_ms ?? 0).toFixed(1) + 'ms';
    document.getElementById('k-queue').textContent = s.redis_queue_depth ?? 0;
    document.getElementById('k-receipts').textContent = (s.receipts && s.receipts.receipt_count) ?? 0;

    const hb = s.receipts && s.receipts.worker_heartbeat;
    const svcs = [
      ['postgres', gw.postgres],
      ['redis', gw.redis],
      ['api-gateway', gw.status === 'ok'],
      ['order-worker', Boolean(hb && hb.status === 'running')],
      ['analytics-service', s.status === 'ok'],
      ['frontend-web', true],
    ];
    document.getElementById('svc-grid').innerHTML = svcs.map(([n, up]) =>
      `<div class="svc"><div class="svc-name">${n}</div><div class="svc-state" style="color:${up?'#86efac':'#fca5a5'}">${up?'● UP':'● DOWN'}</div></div>`
    ).join('');

    const orders = (data.orders && data.orders.orders) || [];
    document.getElementById('orders-body').innerHTML = orders.length
      ? orders.map(o => `<tr>
          <td class="mono">#${o.id}</td>
          <td>${o.customer}</td>
          <td>${o.item}</td>
          <td class="mono">${o.quantity}</td>
          <td class="mono">$${Number(o.total_amount).toFixed(2)}</td>
          <td><span class="badge ${o.status==='FULFILLED'?'ok':'warn'}">${o.status}</span></td>
          <td class="mono">${o.processing_ms ? Number(o.processing_ms).toFixed(1)+'ms' : '-'}</td>
        </tr>`).join('')
      : '<tr><td colspan="7" style="color:var(--muted)">No orders yet — submit one on the right.</td></tr>';

    document.getElementById('receipts-json').textContent = JSON.stringify((data.receipts && data.receipts.receipts) || [], null, 2);
  } catch (err) {
    document.getElementById('mesh-pill').className = 'pill bad';
    document.getElementById('mesh-pill').querySelector('span:last-child').textContent = 'Offline';
  }
}

document.getElementById('order-form').addEventListener('submit', async (e) => {
  e.preventDefault();
  const fd = new FormData(e.target);
  const body = {
    customer: fd.get('customer'),
    item: fd.get('item'),
    quantity: Number(fd.get('quantity')),
    unit_price: Number(fd.get('unit_price')),
  };
  const msg = document.getElementById('form-msg');
  msg.textContent = 'Submitting...';
  const r = await fetch('/api/orders', { method: 'POST', headers: {'Content-Type':'application/json'}, body: JSON.stringify(body) });
  const j = await r.json();
  msg.textContent = r.ok ? `Order #${j.order.id} queued (${j.ingest_latency_ms}ms)` : `Error: ${j.error}`;
  setTimeout(refresh, 400);
});

refresh();
setInterval(refresh, 3000);
</script>
</body>
</html>
"""


def fetch_json(url: str, timeout: float = 3.0):
    try:
        with urlopen(url, timeout=timeout) as resp:
            return json.loads(resp.read().decode("utf-8"))
    except Exception as exc:  # noqa: BLE001
        return {"error": str(exc)}


class Handler(BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        return

    def _send_json(self, code: int, payload: dict):
        body = json.dumps(payload).encode("utf-8")
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        path = urlparse(self.path).path.rstrip("/") or "/"
        if path == "/health":
            return self._send_json(200, {"status": "ok", "service": "frontend-web"})
        if path == "/api/snapshot":
            return self._send_json(
                200,
                {
                    "gateway_health": fetch_json(f"{API_GATEWAY_URL}/health"),
                    "orders": fetch_json(f"{API_GATEWAY_URL}/orders"),
                    "receipts": fetch_json(f"{API_GATEWAY_URL}/receipts"),
                    "stats": fetch_json(f"{ANALYTICS_URL}/stats"),
                },
            )
        if path == "/":
            body = DASHBOARD_HTML.encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        self._send_json(404, {"error": f"Unknown path: {path}"})

    def do_POST(self):
        path = urlparse(self.path).path.rstrip("/") or "/"
        if path != "/api/orders":
            return self._send_json(404, {"error": f"Unknown path: {path}"})
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length) if length > 0 else b"{}"
        try:
            req = Request(
                f"{API_GATEWAY_URL}/orders",
                data=raw,
                headers={"Content-Type": "application/json"},
                method="POST",
            )
            with urlopen(req, timeout=8.0) as resp:
                data = json.loads(resp.read().decode("utf-8"))
                return self._send_json(resp.status, data)
        except Exception as exc:  # noqa: BLE001
            return self._send_json(502, {"error": str(exc)})


def main():
    server = ThreadingHTTPServer(("0.0.0.0", LISTEN_PORT), Handler)

    def _stop(_sig, _frame):
        server.shutdown()
        sys.exit(0)

    signal.signal(signal.SIGTERM, _stop)
    signal.signal(signal.SIGINT, _stop)
    print(f"[frontend-web] Dashboard listening on 0.0.0.0:{LISTEN_PORT}", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
