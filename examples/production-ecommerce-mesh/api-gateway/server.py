#!/usr/bin/env python3
"""Shop Platform API Gateway (pure stdlib HTTP + real Postgres via psql + real Redis RESP)."""

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
import signal
import socket
import sys
import time
from urllib.parse import urlparse
import subprocess

PG_HOST = os.environ.get("POSTGRES_HOST", "postgres")
PG_PORT = str(os.environ.get("POSTGRES_PORT", "5432"))
PG_DB = os.environ.get("POSTGRES_DB", "shop")
PG_USER = os.environ.get("POSTGRES_USER", "shop")
PG_PASSWORD = os.environ.get("POSTGRES_PASSWORD", "shop_secret_2026")

REDIS_HOST = os.environ.get("REDIS_HOST", "redis")
REDIS_PORT = int(os.environ.get("REDIS_PORT", "6379"))
REDIS_QUEUE_KEY = os.environ.get("REDIS_QUEUE_KEY", "orders:queue")
REDIS_EVENTS_CHANNEL = os.environ.get("REDIS_EVENTS_CHANNEL", "orders:events")

RECEIPTS_DIR = os.environ.get("RECEIPTS_DIR", "/shared/contracts/receipts")
LISTEN_PORT = int(os.environ.get("LISTEN_PORT", "8080"))


def sql_str(value: str) -> str:
    return "'" + str(value).replace("'", "''") + "'"


def pg_exec(sql: str) -> str:
    env = os.environ.copy()
    env["PGPASSWORD"] = PG_PASSWORD
    proc = subprocess.run(
        [
            "psql",
            "-h",
            PG_HOST,
            "-p",
            PG_PORT,
            "-U",
            PG_USER,
            "-d",
            PG_DB,
            "-v",
            "ON_ERROR_STOP=1",
            "-t",
            "-A",
            "-c",
            sql,
        ],
        env=env,
        capture_output=True,
        text=True,
        timeout=10,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"psql failed ({proc.returncode}): {proc.stderr.strip()}")
    return proc.stdout.strip()


def pg_json_query(sql: str):
    wrapped = f"SELECT COALESCE(json_agg(t), '[]'::json) FROM ({sql}) t;"
    out = pg_exec(wrapped)
    return json.loads(out) if out else []


def _read_resp_line(f) -> bytes:
    line = f.readline()
    if not line:
        raise ConnectionError("Redis closed connection")
    return line.rstrip(b"\r\n")


def _read_resp(f):
    line = _read_resp_line(f)
    prefix = line[:1]
    body = line[1:]
    if prefix == b"+":
        return body.decode("utf-8", errors="replace")
    if prefix == b"-":
        raise RuntimeError(body.decode("utf-8", errors="replace"))
    if prefix == b":":
        return int(body)
    if prefix == b"$":
        length = int(body)
        if length < 0:
            return None
        data = f.read(length)
        f.read(2)  # CRLF
        return data.decode("utf-8", errors="replace")
    if prefix == b"*":
        count = int(body)
        if count < 0:
            return None
        return [_read_resp(f) for _ in range(count)]
    raise RuntimeError(f"Unexpected RESP prefix: {prefix!r}")


def redis_cmd(*args, timeout: float = 5.0):
    buf = [f"*{len(args)}\r\n".encode("utf-8")]
    for arg in args:
        raw = str(arg).encode("utf-8")
        buf.append(f"${len(raw)}\r\n".encode("utf-8"))
        buf.append(raw)
        buf.append(b"\r\n")
    payload = b"".join(buf)
    with socket.create_connection((REDIS_HOST, REDIS_PORT), timeout=timeout) as sock:
        sock.settimeout(timeout)
        sock.sendall(payload)
        f = sock.makefile("rb")
        try:
            return _read_resp(f)
        finally:
            f.close()


def init_schema():
    os.makedirs(RECEIPTS_DIR, exist_ok=True)
    ddl = """
    CREATE TABLE IF NOT EXISTS orders (
        id BIGSERIAL PRIMARY KEY,
        customer TEXT NOT NULL,
        item TEXT NOT NULL,
        quantity INTEGER NOT NULL CHECK (quantity > 0),
        unit_price NUMERIC(12, 2) NOT NULL CHECK (unit_price >= 0),
        total_amount NUMERIC(12, 2) NOT NULL,
        status TEXT NOT NULL DEFAULT 'PENDING',
        worker_id TEXT,
        processing_ms DOUBLE PRECISION,
        created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
        fulfilled_at TIMESTAMPTZ
    );
    CREATE TABLE IF NOT EXISTS order_events (
        id BIGSERIAL PRIMARY KEY,
        order_id BIGINT NOT NULL REFERENCES orders(id) ON DELETE CASCADE,
        event_type TEXT NOT NULL,
        detail JSONB NOT NULL DEFAULT '{}'::jsonb,
        created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
    );
    """
    pg_exec(ddl)


def wait_for_dependencies():
    deadline = time.monotonic() + 45.0
    last_err = ""
    while time.monotonic() < deadline:
        try:
            init_schema()
            pong = redis_cmd("PING")
            if pong == "PONG":
                print(
                    f"[api-gateway] Ready: Postgres={PG_HOST}:{PG_PORT}/{PG_DB}, "
                    f"Redis={REDIS_HOST}:{REDIS_PORT}, Receipts={RECEIPTS_DIR}",
                    flush=True,
                )
                return
        except Exception as exc:  # noqa: BLE001
            last_err = str(exc)
            time.sleep(0.5)
    print(f"[api-gateway] Dependency wait warning: {last_err}", flush=True)


def list_receipts():
    receipts = []
    if not os.path.isdir(RECEIPTS_DIR):
        return receipts
    for name in sorted(os.listdir(RECEIPTS_DIR)):
        if not name.endswith(".json"):
            continue
        path = os.path.join(RECEIPTS_DIR, name)
        try:
            with open(path, "r", encoding="utf-8") as f:
                receipts.append(json.load(f))
        except Exception:  # noqa: BLE001
            continue
    return receipts


class Handler(BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        return

    def _send_json(self, code: int, payload: dict):
        body = json.dumps(payload).encode("utf-8")
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Access-Control-Allow-Origin", "*")
        self.end_headers()
        self.wfile.write(body)

    def do_OPTIONS(self):
        self.send_response(204)
        self.send_header("Access-Control-Allow-Origin", "*")
        self.send_header("Access-Control-Allow-Methods", "GET, POST, OPTIONS")
        self.send_header("Access-Control-Allow-Headers", "Content-Type")
        self.end_headers()

    def do_GET(self):
        path = urlparse(self.path).path.rstrip("/") or "/"
        if path == "/health":
            pg_ok = False
            redis_ok = False
            contracts_ok = False
            errors = []
            try:
                pg_ok = pg_exec("SELECT 1;") == "1"
            except Exception as exc:  # noqa: BLE001
                errors.append(f"postgres: {exc}")
            try:
                redis_ok = redis_cmd("PING") == "PONG"
            except Exception as exc:  # noqa: BLE001
                errors.append(f"redis: {exc}")
            try:
                os.makedirs(RECEIPTS_DIR, exist_ok=True)
                probe = os.path.join(RECEIPTS_DIR, ".healthcheck")
                with open(probe, "w", encoding="utf-8") as f:
                    f.write("ok")
                os.remove(probe)
                contracts_ok = True
            except Exception as exc:  # noqa: BLE001
                errors.append(f"contracts: {exc}")

            healthy = pg_ok and redis_ok and contracts_ok
            return self._send_json(
                200 if healthy else 503,
                {
                    "status": "ok" if healthy else "degraded",
                    "service": "api-gateway",
                    "postgres": pg_ok,
                    "redis": redis_ok,
                    "contracts_bus": contracts_ok,
                    "errors": errors,
                },
            )

        if path == "/orders":
            try:
                rows = pg_json_query(
                    "SELECT id, customer, item, quantity, unit_price::float8, "
                    "total_amount::float8, status, worker_id, processing_ms, "
                    "created_at, fulfilled_at FROM orders ORDER BY id DESC LIMIT 100"
                )
                return self._send_json(200, {"orders": rows, "count": len(rows)})
            except Exception as exc:  # noqa: BLE001
                return self._send_json(500, {"error": str(exc)})

        if path.startswith("/orders/"):
            order_id_str = path.split("/", 2)[2]
            if not order_id_str.isdigit():
                return self._send_json(400, {"error": "Invalid order id"})
            try:
                rows = pg_json_query(
                    f"SELECT id, customer, item, quantity, unit_price::float8, "
                    f"total_amount::float8, status, worker_id, processing_ms, "
                    f"created_at, fulfilled_at FROM orders WHERE id = {int(order_id_str)}"
                )
                if not rows:
                    return self._send_json(404, {"error": "Order not found"})
                return self._send_json(200, {"order": rows[0]})
            except Exception as exc:  # noqa: BLE001
                return self._send_json(500, {"error": str(exc)})

        if path == "/receipts":
            receipts = list_receipts()
            return self._send_json(200, {"receipts": receipts, "count": len(receipts)})

        return self._send_json(404, {"error": f"Unknown endpoint: {path}"})

    def do_POST(self):
        path = urlparse(self.path).path.rstrip("/") or "/"
        if path != "/orders":
            return self._send_json(404, {"error": f"Unknown endpoint: {path}"})

        t0 = time.perf_counter()
        try:
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length) if length > 0 else b"{}"
            payload = json.loads(raw.decode("utf-8"))
        except Exception as exc:  # noqa: BLE001
            return self._send_json(400, {"error": f"Invalid JSON body: {exc}"})

        customer = str(payload.get("customer", "")).strip()
        item = str(payload.get("item", "")).strip()
        try:
            quantity = int(payload.get("quantity", 1))
            unit_price = round(float(payload.get("unit_price", 0.0)), 2)
        except Exception:  # noqa: BLE001
            return self._send_json(400, {"error": "quantity and unit_price must be numeric"})

        if not customer or not item or quantity <= 0 or unit_price < 0:
            return self._send_json(
                400,
                {"error": "Required: customer, item, quantity > 0, unit_price >= 0"},
            )

        total_amount = round(quantity * unit_price, 2)
        try:
            created_json = pg_exec(
                "WITH ins AS ("
                f"  INSERT INTO orders (customer, item, quantity, unit_price, total_amount, status) "
                f"  VALUES ({sql_str(customer)}, {sql_str(item)}, {quantity}, {unit_price:.2f}, {total_amount:.2f}, 'PENDING') "
                "  RETURNING id, customer, item, quantity, unit_price::float8, total_amount::float8, status, created_at"
                "), evt AS ("
                "  INSERT INTO order_events (order_id, event_type, detail) "
                "  SELECT id, 'CREATED', jsonb_build_object('source', 'api-gateway') FROM ins"
                ") "
                "SELECT row_to_json(ins) FROM ins;"
            )
            order = json.loads(created_json)

            job = {
                "order_id": order["id"],
                "customer": customer,
                "item": item,
                "quantity": quantity,
                "unit_price": unit_price,
                "total_amount": total_amount,
                "enqueued_at": time.time(),
            }
            job_str = json.dumps(job)
            queue_depth = redis_cmd("LPUSH", REDIS_QUEUE_KEY, job_str)
            redis_cmd("PUBLISH", REDIS_EVENTS_CHANNEL, job_str)

            latency_ms = round((time.perf_counter() - t0) * 1000.0, 2)
            return self._send_json(
                201,
                {
                    "status": "accepted",
                    "order": order,
                    "queue_depth": queue_depth,
                    "ingest_latency_ms": latency_ms,
                },
            )
        except Exception as exc:  # noqa: BLE001
            return self._send_json(500, {"error": str(exc)})


def main():
    wait_for_dependencies()
    server = ThreadingHTTPServer(("0.0.0.0", LISTEN_PORT), Handler)

    def _stop(_sig, _frame):
        server.shutdown()
        sys.exit(0)

    signal.signal(signal.SIGTERM, _stop)
    signal.signal(signal.SIGINT, _stop)
    print(f"[api-gateway] Listening on 0.0.0.0:{LISTEN_PORT}", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
