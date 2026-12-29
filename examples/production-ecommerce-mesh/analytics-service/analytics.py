#!/usr/bin/env python3
"""Shop Platform Analytics Service: aggregates live Postgres, Redis, and ext4 receipt metrics."""

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
import signal
import socket
import subprocess
import sys
import time
from urllib.parse import urlparse

PG_HOST = os.environ.get("POSTGRES_HOST", "postgres")
PG_PORT = str(os.environ.get("POSTGRES_PORT", "5432"))
PG_DB = os.environ.get("POSTGRES_DB", "shop")
PG_USER = os.environ.get("POSTGRES_USER", "shop")
PG_PASSWORD = os.environ.get("POSTGRES_PASSWORD", "shop_secret_2026")

REDIS_HOST = os.environ.get("REDIS_HOST", "redis")
REDIS_PORT = int(os.environ.get("REDIS_PORT", "6379"))
REDIS_QUEUE_KEY = os.environ.get("REDIS_QUEUE_KEY", "orders:queue")

CONTRACTS_DIR = os.environ.get("CONTRACTS_DIR", "/shared/contracts")
RECEIPTS_DIR = os.environ.get("RECEIPTS_DIR", "/shared/contracts/receipts")
LISTEN_PORT = int(os.environ.get("LISTEN_PORT", "8081"))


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
        f.read(2)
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


def read_receipt_stats():
    count = 0
    revenue = 0.0
    latencies = []
    if os.path.isdir(RECEIPTS_DIR):
        for name in sorted(os.listdir(RECEIPTS_DIR)):
            if not name.endswith(".json"):
                continue
            try:
                with open(os.path.join(RECEIPTS_DIR, name), "r", encoding="utf-8") as f:
                    r = json.load(f)
                count += 1
                revenue += float(r.get("total_amount", 0.0))
                if r.get("processing_ms") is not None:
                    latencies.append(float(r["processing_ms"]))
            except Exception:  # noqa: BLE001
                continue
    heartbeat = None
    hb_path = os.path.join(CONTRACTS_DIR, "worker_heartbeat.json")
    if os.path.isfile(hb_path):
        try:
            with open(hb_path, "r", encoding="utf-8") as f:
                heartbeat = json.load(f)
        except Exception:  # noqa: BLE001
            heartbeat = None
    return {
        "receipt_count": count,
        "receipt_revenue": round(revenue, 2),
        "avg_receipt_latency_ms": round(sum(latencies) / len(latencies), 2) if latencies else 0.0,
        "worker_heartbeat": heartbeat,
    }


def compute_stats():
    pg_stats = {
        "total_orders": 0,
        "fulfilled_orders": 0,
        "pending_orders": 0,
        "total_revenue": 0.0,
        "avg_processing_ms": 0.0,
        "min_processing_ms": 0.0,
        "max_processing_ms": 0.0,
    }
    try:
        out = pg_exec(
            "SELECT row_to_json(s) FROM ("
            "  SELECT "
            "    COUNT(*)::int AS total_orders, "
            "    COUNT(*) FILTER (WHERE status = 'FULFILLED')::int AS fulfilled_orders, "
            "    COUNT(*) FILTER (WHERE status = 'PENDING')::int AS pending_orders, "
            "    ROUND(COALESCE(SUM(total_amount), 0), 2)::float8 AS total_revenue, "
            "    ROUND(COALESCE(AVG(processing_ms), 0)::numeric, 2)::float8 AS avg_processing_ms, "
            "    ROUND(COALESCE(MIN(processing_ms), 0)::numeric, 2)::float8 AS min_processing_ms, "
            "    ROUND(COALESCE(MAX(processing_ms), 0)::numeric, 2)::float8 AS max_processing_ms "
            "  FROM orders"
            ") s;"
        )
        if out:
            pg_stats = json.loads(out)
    except Exception as exc:  # noqa: BLE001
        pg_stats["error"] = str(exc)

    queue_depth = 0
    redis_fulfilled = 0
    try:
        queue_depth = int(redis_cmd("LLEN", REDIS_QUEUE_KEY) or 0)
        redis_fulfilled = int(redis_cmd("GET", "orders:fulfilled_count") or 0)
    except Exception:  # noqa: BLE001
        pass

    bus_stats = read_receipt_stats()
    return {
        "status": "ok",
        "service": "analytics-service",
        "total_orders": pg_stats.get("total_orders", 0),
        "fulfilled_orders": pg_stats.get("fulfilled_orders", 0),
        "pending_orders": pg_stats.get("pending_orders", 0),
        "total_revenue": pg_stats.get("total_revenue", 0.0),
        "avg_processing_ms": pg_stats.get("avg_processing_ms", 0.0),
        "min_processing_ms": pg_stats.get("min_processing_ms", 0.0),
        "max_processing_ms": pg_stats.get("max_processing_ms", 0.0),
        "redis_queue_depth": queue_depth,
        "redis_fulfilled_count": redis_fulfilled,
        "receipts": bus_stats,
        "postgres_receipt_match": (
            pg_stats.get("fulfilled_orders", 0) == bus_stats["receipt_count"]
            and round(float(pg_stats.get("total_revenue", 0.0)), 2) == bus_stats["receipt_revenue"]
            if pg_stats.get("pending_orders", 0) == 0
            else False
        ),
    }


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

    def do_GET(self):
        path = urlparse(self.path).path.rstrip("/") or "/"
        if path == "/health":
            pg_ok = False
            redis_ok = False
            try:
                pg_ok = pg_exec("SELECT 1;") == "1"
            except Exception:  # noqa: BLE001
                pg_ok = False
            try:
                redis_ok = redis_cmd("PING") == "PONG"
            except Exception:  # noqa: BLE001
                redis_ok = False
            return self._send_json(
                200 if (pg_ok and redis_ok) else 503,
                {
                    "status": "ok" if (pg_ok and redis_ok) else "degraded",
                    "service": "analytics-service",
                    "postgres": pg_ok,
                    "redis": redis_ok,
                },
            )
        if path == "/stats":
            return self._send_json(200, compute_stats())
        return self._send_json(404, {"error": f"Unknown endpoint: {path}"})


def main():
    deadline = time.monotonic() + 30.0
    while time.monotonic() < deadline:
        try:
            if pg_exec("SELECT 1;") == "1" and redis_cmd("PING") == "PONG":
                break
        except Exception:  # noqa: BLE001
            time.sleep(0.5)

    server = ThreadingHTTPServer(("0.0.0.0", LISTEN_PORT), Handler)

    def _stop(_sig, _frame):
        server.shutdown()
        sys.exit(0)

    signal.signal(signal.SIGTERM, _stop)
    signal.signal(signal.SIGINT, _stop)
    print(f"[analytics-service] Listening on 0.0.0.0:{LISTEN_PORT}", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
